use thiserror::Error;

#[derive(Error, Debug)]
pub enum TapeError {
    /// Only the controller that rejected this exact UNLOAD under its
    /// dispatch lock may certify non-execution. Never infer from sense.
    #[error("原带位证明已失效，控制器确认未执行 UNLOAD")]
    UnloadNotDispatched,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[cfg(feature = "fdb")]
    /// Issued by the local guard only, before submitting the named CDB.
    /// Device status or a failed transport never establishes non-dispatch.
    #[error("SG 路径重新核验使原通道失效，未发出命令 0x{opcode:02x}")]
    SgPathRecheckedBeforeDispatch { opcode: u8 },

    #[error(
        "SCSI command failed: status={status:#04x}, sense_key={sense_key:#04x}, asc={asc:#04x}, ascq={ascq:#04x}, sense={sense:?}"
    )]
    ScsiCommand {
        status: u8,
        sense_key: u8,
        asc: u8,
        ascq: u8,
        /// 未提供原始 sense 时，不能据此授权擦除或归因介质故障。
        sense: Option<Box<crate::scsi::sense::SenseInfo>>,
    },

    /// An invalid signed SG residual must never become a successful WRITE.
    #[error(
        "SCSI write returned invalid residual: status={status:#04x}, requested={requested}, resid={residual}, sense={sense:?}"
    )]
    ScsiWriteResidual {
        status: u8,
        requested: u32,
        residual: i32,
        sense: Box<crate::scsi::sense::SenseInfo>,
    },

    /// SCSI status 0x18: 另一个 initiator 持有 Persistent Reservation。
    /// 排查：`sg_persist --in -r /dev/sgX` 看 reservation holder key。
    #[error(
        "SCSI reservation conflict on {device}: another initiator holds the reservation \
             (run `sg_persist --in -r {device}` to see holder key, then coordinate release)"
    )]
    ReservationConflict { device: String },

    /// A read failed while rechecking an already scoped and unambiguous FC path.
    #[error("设备 {device} {command} 暂不可用：{source}")]
    ScopedInquiryUnavailable {
        device: String,
        command: &'static str,
        #[source]
        source: Box<TapeError>,
    },

    /// 持有者自检失败：设备报告的预留持有者不是本轮的键。必须停止，不得自动恢复预留。
    #[error("执行资格已失去 ({device}): {detail}")]
    OwnershipLost { device: String, detail: String },

    #[error("带库{library}正在执行机械维护，请稍后重试")]
    MaintenanceBusy { library: String },

    /// SCSI status 0x08: 目标暂忙（例如机械手或 drive 正在执行其它命令）。
    #[error("SCSI target busy on {device}")]
    Busy { device: String },

    /// 其它非 GOOD/CHECK CONDITION 的 SCSI status（task set full、ACA active 等）。
    #[error("SCSI command returned unexpected status {status:#04x} on {device}")]
    ScsiStatus { device: String, status: u8 },

    #[error("SCSI host error: {0:#06x}")]
    ScsiHost(u16),

    #[error("SCSI driver error: {0:#06x}")]
    ScsiDriver(u16),

    /// 命令在 SCSI 层报成功，但事后读到的库状态与预期不符
    /// （比如 MOVE MEDIUM 返回 OK 但 source/dest 没换过来）。
    #[error("Library state inconsistent after operation: {0}")]
    InconsistentState(String),

    #[error("本地读取存储准入失败: {reason}")]
    LocalCapacity { reason: String },

    #[error("本地读取文件系统空间不足: {reason}")]
    LocalSpace { reason: String },

    #[error("Device not ready: {0}")]
    NotReady(String),
    #[error("完整库存中驱动器元素 {addresses:?} 有带但无法读取条码")]
    UnreadableDriveBarcode { addresses: Vec<u16> },
    #[error("磁带 {barcode} 离线或在黑名单中，暂不能执行数据读写")]
    MediaUnavailable { barcode: String },

    #[error("池 {pool} 正在接入介质，暂不能开始新写入")]
    PoolBusy { pool: String },

    #[error("Move failed: {reason}")]
    MoveFailed { reason: String },

    /// 命令被前置守护拒绝（破坏性操作未带确认 flag、参数互斥违反等）。
    /// 区别于 MoveFailed：本错误表示命令没有发出，硬件状态未变化。
    #[error("Refused: {reason}")]
    Refused { reason: String },

    #[error("磁带副本正文校验失败: {0}")]
    ReadIntegrity(&'static str),

    #[error("Invalid response: expected {expected} bytes, got {actual}")]
    InvalidResponse { expected: usize, actual: usize },

    #[error("Nix errno: {0}")]
    Nix(#[from] nix::errno::Errno),

    #[error("LTFS format error: {0}")]
    Ltfs(String),

    #[error("XML error: {0}")]
    Xml(String),

    /// XML 库返回的原始错误（保留 source 链便于 `Error::source()` 调试）。
    /// `?` 操作符从 `quick_xml::Error` 自动归到这里。
    #[error("XML parse error")]
    XmlSource(#[from] quick_xml::Error),

    /// 恢复协议无法建立可信视图或安全追加资格；不自动修复，交由运维处置。
    #[error("Recovery restricted: {reason}")]
    RecoveryRestricted { reason: String },

    /// 卷提交在某个阶段失败。`stage` 标明设备副作用可能到达的位置：
    /// 索引写入及之后的阶段都意味着"结果未定"，须重新挂载经恢复协议核实。
    #[error("Commit failed at {stage}: {source}")]
    CommitFailed {
        stage: String,
        #[source]
        source: Box<TapeError>,
    },

    #[error("Catalog error: {0}")]
    Catalog(String),

    #[error("带库纳管正在等待续跑")]
    OnboardPaused,

    /// A clean, same-UUID medium changed outside the catalog, without owned
    /// work that could explain it. Keep management reachable; do not adopt it.
    #[error(
        "卷 {volume} 的带内索引尚未导入（FDB代数 {observed_generation}，带内代数 {media_generation}）；请执行 tape import"
    )]
    MediaImportRequired {
        volume: uuid::Uuid,
        observed_generation: u64,
        media_generation: u64,
    },

    /// SQLite 返回的原始错误（保留 source 链）。
    /// `?` 从 `rusqlite::Error` 自动归到这里。
    #[error("Catalog DB error")]
    CatalogDb(#[from] rusqlite::Error),
}

impl From<std::str::Utf8Error> for TapeError {
    fn from(e: std::str::Utf8Error) -> Self {
        TapeError::Ltfs(format!("utf8: {}", e))
    }
}

impl From<std::num::ParseIntError> for TapeError {
    fn from(e: std::num::ParseIntError) -> Self {
        TapeError::Ltfs(format!("parse int: {}", e))
    }
}

pub type Result<T> = std::result::Result<T, TapeError>;

impl TapeError {
    /// 保留提交阶段包装内的原始 SCSI 诊断；诊断本身不授予重试或写入权限。
    pub fn sense_info(&self) -> Option<&crate::scsi::sense::SenseInfo> {
        match self {
            Self::ScsiCommand { sense, .. } => sense.as_deref(),
            Self::ScsiWriteResidual { sense, .. } => Some(sense.as_ref()),
            Self::CommitFailed { source, .. } => source.sense_info(),
            _ => None,
        }
    }
}
