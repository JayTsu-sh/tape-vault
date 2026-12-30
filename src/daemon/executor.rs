//! 执行器共享的设备发现、控制消息与介质操作。

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use log::info;

pub(super) mod management;

use super::file_service::FileService;
use super::permission::Permission;
use crate::changer::commands::MediumChanger;
use crate::changer::element::ElementType;
use crate::error::{Result, TapeError};
use crate::ltfs::index_projection::VolumePathRecord;
use crate::ltfs::volume::LtfsVolume;
use crate::scsi::device::ScsiDevice;
use crate::scsi::inquiry::{enumerate_sg_nodes, read_unit_serial_checked, standard_inquiry};
use crate::scsi::reservation::{self, ReservationKey, ownership_lost};
use crate::scsi::transport::ScsiTransport;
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
    pub dev: Box<dyn ScsiTransport + Send>,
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
    pub(crate) fn open_paths(&self, paths: Vec<std::path::PathBuf>) -> Result<Vec<ManagedDevice>> {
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
            let Ok(inquiry) = standard_inquiry(&dev) else {
                continue;
            };
            let Ok(serial) = read_unit_serial_checked(&dev, inquiry.peripheral_type) else {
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
                if inquiry.peripheral_type
                    != match wanted[i].1 {
                        DeviceKind::Changer => 8,
                        DeviceKind::Drive => 1,
                    }
                {
                    continue;
                }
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

/// 离线核验只探测 sysfs 身份匹配的路径与显式授权的候选路径。
#[cfg(feature = "fdb")]
pub struct OfflineSgProvider {
    pub(super) spec: super::discovery::DynamicDeviceSpec,
    candidates: Vec<std::path::PathBuf>,
    exclusions: Vec<std::path::PathBuf>,
}

#[cfg(feature = "fdb")]
impl OfflineSgProvider {
    pub fn from_registration(
        provider: &crate::managed_catalog::ManagedPhysicalLibrary,
        candidates: Vec<std::path::PathBuf>,
    ) -> crate::error::Result<Self> {
        if !provider.has_complete_models() {
            return Err(crate::error::TapeError::NotReady(
                "离线操作缺少登记设备型号".into(),
            ));
        }
        let mut spec = super::discovery::DynamicDeviceSpec::library(
            &provider.changer_serial,
            provider.changer_target_port.clone(),
            provider.drive_serials.clone(),
        );
        spec.registered_models = provider.device_models.clone();
        Ok(Self {
            spec,
            candidates,
            exclusions: Vec::new(),
        })
    }

    pub fn with_identity_exclusions(mut self, paths: Vec<std::path::PathBuf>) -> Self {
        self.exclusions = paths;
        self
    }

    /// Select only a single verified local path for a scoped runtime.
    pub fn open_scoped(&self) -> Result<Box<dyn ScsiTransport + Send>> {
        let mut found = self.open_all()?;
        if found.len() != 1 {
            return Err(TapeError::NotReady("驱动器级运行时须绑定单一设备".into()));
        }
        Ok(found.pop().expect("已验证唯一设备").dev)
    }
}

#[cfg(feature = "fdb")]
impl DeviceProvider for OfflineSgProvider {
    fn open_all(&self) -> Result<Vec<ManagedDevice>> {
        super::discovery::open_offline_sg_scope(&self.spec, &self.candidates, &self.exclusions)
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
    #[cfg(feature = "fdb")]
    ClaimLoadedWriter {
        round: u64,
        volume: uuid::Uuid,
        reply: Sender<std::result::Result<u64, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    BorrowReclaimDrive {
        parent: Box<crate::managed_catalog::ReclaimReservation>,
        epoch: u64,
        round: u64,
        reply: Sender<std::result::Result<super::drive::BorrowedReclaimDrive, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    WriteLoadedDrive {
        round: u64,
        epoch: u64,
        intent: Box<crate::managed_catalog::ActiveFileRequest>,
        body: write_queue::WriteBody,
        queue: write_queue::WriteArrival,
        reply: Sender<std::result::Result<u64, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    ResumeRange {
        admission: DeviceActivityAdmission,
        target: Box<crate::managed_catalog::RangeResumeTarget>,
        body: write_queue::WriteBody,
        reply: Sender<std::result::Result<u64, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    ReadLoadedDrive {
        admission: Option<DeviceActivityAdmission>,
        round: u64,
        volume: uuid::Uuid,
        target: LoadedRead,
        reply: Sender<std::result::Result<std::fs::File, ReadError>>,
    },
    #[cfg(feature = "fdb")]
    FdbStreamLoaded {
        admission: Option<DeviceActivityAdmission>,
        target: LoadedRead,
        owner: (u64, uuid::Uuid),
        request: super::media_read::range::StreamReadRequest,
        prepared: Option<Box<super::media_read::range::PreparedWholeRead>>,
        output: super::media_read::range::RangeOutput,
    },
    /// 计划停机：落带、退带、释放预留，然后经 `done` 回执。见 `shut_down`。
    Shutdown { done: Option<Sender<()>> },
}

#[cfg(feature = "fdb")]
#[derive(Debug)]
pub enum LoadedRead {
    File {
        path: String,
        pool: uuid::Uuid,
        object: Option<(uuid::Uuid, u64)>,
    },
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

#[cfg(test)]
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
    #[cfg(feature = "fdb")]
    ChangerPeerDeferred {
        activity: super::permission::DeviceActivityState,
        until: Instant,
    },
    #[cfg(feature = "fdb")]
    ChangerMoveProgress {
        round: u64,
        deadline: Instant,
    },
    #[cfg(feature = "fdb")]
    ChangerOnline {
        round: u64,
    },
    #[cfg(feature = "fdb")]
    ReclaimPlacement(Option<(String, String)>),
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
        /// The failed changer belongs to an automatically resumed FC admission.
        auto_fc_resume: bool,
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
        files: Vec<VolumePathRecord>,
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

#[cfg(feature = "fdb")]
pub(super) mod operation_guard;

#[cfg(feature = "fdb")]
pub(in crate::daemon) mod intake;
#[cfg(feature = "fdb")]
pub(super) mod monitor;
#[cfg(feature = "fdb")]
mod reclaim;
#[cfg(feature = "fdb")]
pub(in crate::daemon) use reclaim::{
    FreshReclaimGroupIo, ObserveReclaimGroupIo, OriginalAttemptProbeIo, drive_pair_copy_step,
};
#[cfg(all(test, feature = "fdb"))]
mod reclaim_spool_test_hook;
#[cfg(feature = "fdb")]
pub(super) mod writing;

#[cfg(feature = "fdb")]
pub(super) mod read_queue;
#[cfg(feature = "fdb")]
pub(super) mod write_queue;

#[cfg(all(test, feature = "fdb"))]
pub(crate) fn fixture_direct_reader(
    data: Vec<u8>,
    abort_after_write: Option<Box<dyn Fn() -> bool + Send>>,
) -> (Box<dyn std::io::Read + Send>, std::thread::JoinHandle<()>) {
    let (body, sender) = write_queue::WriteBody::stream();
    let producer = std::thread::spawn(move || {
        futures_executor::block_on(async {
            for record in data.chunks(crate::tape::commands::BATCH_RECORD_BYTES) {
                sender.send_record(record.to_vec()).await.unwrap();
                if let Some(written) = &abort_after_write {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !written() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "simulated first WRITE did not start"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    return;
                }
            }
            sender.finish().await.unwrap();
        });
    });
    let crate::daemon::media_write::UploadSource::Direct(body) = body.media_source() else {
        panic!("direct input")
    };
    (body.open().unwrap(), producer)
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) fn fixture_cancelled_direct_prime() -> std::io::Result<()> {
    let (body, sender) = write_queue::WriteBody::stream();
    drop(sender);
    body.prime_direct()
}

#[cfg(feature = "fdb")]
pub(in crate::daemon) mod assign;
#[cfg(feature = "fdb")]
pub(in crate::daemon) mod initialize;

#[cfg(feature = "fdb")]
mod library_handoff;
#[cfg(feature = "fdb")]
pub(super) use library_handoff::require_handoff_released;
#[cfg(feature = "fdb")]
pub(crate) use library_handoff::{OfflineLogicalLibraryInventory, OfflineSharedIeInventory};
#[cfg(feature = "fdb")]
pub use library_handoff::{
    activate_logical_library_offline, apply_shared_ie_layout_offline,
    logical_activation_device_scope, verify_library_acquire_offline,
    verify_library_release_offline,
};

/// Shared catalog identity for independently fenced physical actors.
#[cfg(feature = "fdb")]
#[derive(Clone)]
pub struct DeviceCatalog {
    pub catalog: Arc<crate::managed_catalog::ManagedCatalog>,
    pub serial: String,
    pub route: crate::managed_catalog::ActiveLibraryRoute,
    pub storage: super::media_read::ReadStorageBudget,
}

/// An FDB marker for queued work and active or unconfirmed device commands.
#[cfg(feature = "fdb")]
pub struct DeviceActivityAdmission {
    catalog: crate::managed_catalog::ManagedCatalog,
    key: Vec<u8>,
    commands_confirmed: bool,
    runtime: tokio::runtime::Handle,
}

#[cfg(feature = "fdb")]
impl std::fmt::Debug for DeviceActivityAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceActivityAdmission")
            .field("commands_confirmed", &self.commands_confirmed)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "fdb")]
impl DeviceActivityAdmission {
    pub(super) async fn begin(
        control: &DeviceCatalog,
        owner: &crate::managed_catalog::DriveReadOwner,
    ) -> crate::managed_catalog::Result<Self> {
        Self::begin_on_route(&control.catalog, &control.serial, control.route, owner).await
    }

    pub(super) async fn begin_on_route(
        catalog: &crate::managed_catalog::ManagedCatalog,
        serial: &str,
        route: crate::managed_catalog::ActiveLibraryRoute,
        owner: &crate::managed_catalog::DriveReadOwner,
    ) -> crate::managed_catalog::Result<Self> {
        // The booking task owns the guard even if the HTTP caller is cancelled
        // while FDB commits. An unclaimed result drops the marker without I/O.
        let catalog = catalog.clone();
        let serial = serial.to_owned();
        let owner = owner.clone();
        tokio::spawn(async move {
            let key = catalog
                .begin_release_read_activity(&serial, route, &owner)
                .await?;
            Ok(Self::with_key(catalog, key))
        })
        .await
        .map_err(|_| crate::managed_catalog::CatalogError::OwnerFenced)?
    }

    pub(super) async fn begin_inventory(
        control: &DeviceCatalog,
        claim: crate::managed_catalog::DeviceClaim,
    ) -> crate::managed_catalog::Result<Option<Self>> {
        let control = control.clone();
        tokio::spawn(async move {
            let key = control
                .catalog
                .begin_changer_inventory_observation(&control.serial, control.route, claim)
                .await?;
            Ok(key.map(|key| Self::with_key((*control.catalog).clone(), key)))
        })
        .await
        .map_err(|_| crate::managed_catalog::CatalogError::OwnerFenced)?
    }

    fn with_key(catalog: crate::managed_catalog::ManagedCatalog, key: Vec<u8>) -> Self {
        Self {
            catalog,
            key,
            commands_confirmed: true,
            runtime: tokio::runtime::Handle::current(),
        }
    }

    pub(super) fn run<T>(
        mut self,
        operation: impl FnOnce() -> std::result::Result<T, ReadError>,
    ) -> std::result::Result<T, ReadError> {
        self.set_commands_confirmed(false);
        let result = operation();
        self.set_commands_confirmed(!matches!(result, Err(ReadError::Lost(_))));
        result
    }

    pub(super) fn set_commands_confirmed(&mut self, confirmed: bool) {
        self.commands_confirmed = confirmed;
    }
}

#[cfg(feature = "fdb")]
impl Drop for DeviceActivityAdmission {
    fn drop(&mut self) {
        if !self.commands_confirmed {
            return;
        }
        let key = std::mem::take(&mut self.key);
        let catalog = self.catalog.clone();
        self.runtime.spawn(async move {
            if let Err(error) = catalog.finish_release_read_activity(&key).await {
                log::warn!("带库读活动记录仍待结清：{error}");
            }
        });
    }
}

// 仅用于转移 Box 所有权，不会执行设备命令。
struct ClosedTransport;
impl ScsiTransport for ClosedTransport {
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

/// 换带器视角下的一个驱动器。
struct DriveSlot {
    /// 在当前已验证驱动器列表中的下标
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

fn inventory_for_drives<'a>(
    drives: impl Iterator<Item = (usize, &'a str)> + Clone,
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
    if strict {
        let addresses: Vec<_> = elems
            .iter()
            .filter(|e| {
                e.element_type == ElementType::DataTransfer
                    && e.full
                    && e.volume_tag.as_deref().is_none_or(|s| s.trim().is_empty())
            })
            .map(|e| e.address)
            .collect();
        if !addresses.is_empty() {
            return Err(TapeError::UnreadableDriveBarcode { addresses });
        }
    }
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
                let Some(id) = e.drive_serial() else {
                    continue;
                };
                let matches: Vec<_> = drives
                    .clone()
                    .filter(|&(_, serial)| id == serial)
                    .map(|(index, _)| index)
                    .collect();
                if strict && matches.len() > 1 {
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
        let expected = drives.count();
        let unique: std::collections::BTreeSet<_> = inv.drives.iter().map(|d| d.dev).collect();
        if unique.len() != expected || inv.drives.len() != expected {
            return Err(TapeError::NotReady(
                "FDB 库存无法唯一映射全部配置驱动器".into(),
            ));
        }
    }
    Ok(inv)
}

#[cfg(test)]
use crate::changer::element::{ElementAddressMap, ElementStatus};
#[cfg(test)]
pub(in crate::daemon) fn test_inventory() -> (ElementAddressMap, Vec<ElementStatus>) {
    use ElementType::*;
    let map = ElementAddressMap {
        transport_start: 0,
        transport_count: 1,
        storage_start: 1001,
        storage_count: 2,
        ie_start: 101,
        ie_count: 2,
        dt_start: 1,
        dt_count: 2,
    };
    let rows = [
        (Transport, 0),
        (Storage, 1001),
        (Storage, 1002),
        (ImportExport, 101),
        (ImportExport, 102),
        (DataTransfer, 1),
        (DataTransfer, 2),
    ]
    .into_iter()
    .map(|(element_type, address)| {
        let full = address == map.storage_start;
        let drive_id =
            (element_type == DataTransfer).then(|| format!("SIMDRV{:04}", address - map.dt_start));
        let drive_identifier =
            drive_id
                .as_ref()
                .map(|serial| crate::changer::element::DriveIdentifier {
                    code_set: 2,
                    identifier_type: 0,
                    raw: serial.as_bytes().to_vec(),
                });
        ElementStatus {
            address,
            element_type,
            full,
            accessible: Some(true),
            import_enabled: Some(true),
            export_enabled: Some(true),
            operator_inserted: Some(false),
            exception: false,
            asc: 0,
            ascq: 0,
            disabled: false,
            medium_type: Some(1),
            volume_tag: full.then(|| "TEST01L8".into()),
            source_address: None,
            drive_id,
            drive_identifier,
        }
    })
    .collect();
    (map, rows)
}

#[cfg(test)]
mod read_error_tests {
    use super::*;

    #[test]
    fn strict_inventory_reports_every_missing_drive_barcode() {
        let (map, mut rows) = test_inventory();
        let first = map.dt_start;
        for row in rows
            .iter_mut()
            .filter(|row| row.element_type == ElementType::DataTransfer)
        {
            row.full = true;
            row.volume_tag = None;
        }
        let drives = ["SIMDRV0000", "SIMDRV0001"];
        assert!(
            matches!(inventory_for_drives(drives.into_iter().enumerate(),&rows,true),
            Err(TapeError::UnreadableDriveBarcode {addresses}) if addresses == [first, first+1])
        );
    }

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
