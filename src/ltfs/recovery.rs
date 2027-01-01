//! D02 恢复协议：末构造定位、尾部分类、回指链核验与安全追加位置判定。
//!
//! 对应 `.scratch/ltfs-ha/recovery-tail-protocol.md`。只读核验，不修改介质：
//!
//! 1. 每个分区 `SPACE` 到 EOD 取 `E`，反向按文件标记步进找到最后一个构造
//!    `[FM][records][FM]`，解析并核验自指针（卷 UUID、分区、起始块）。
//!    自指针不符的按 LTFS 2.5.1 §5.4.2 视为数据 extent，继续向前找。
//! 2. 末索引之后到 `E` 的区域分类为 T0 完整 / T1 未索引数据 / T2 残缺索引 /
//!    T3 假索引 / T4 未知。
//! 3. 增量必须重放到 Full 基线；异常挂载及显式审计沿回指核验历史 Full 链。
//!    正常挂载只有在双分区新鲜 VCI 与实际最新 Full 构造一致时省去历史扫描。
//! 4. 检查视图限制、DP 尾部及追加位置算术，并用 LOCATE/READ POSITION 复核后
//!    才放行追加；IP 落后可作为维护债务，不能冒充已更新。
//!
//! 预算耗尽或证据不足时给出受限结论，不猜测、不试写。
//!
//! 快速路径（§10.3）：读介质 VCR 与各分区 VCI；某分区 VCI 中的 VCR 与当前 VCR
//! 相等且有效时，其 block number 作为该分区末索引的定位提示——仍要读取并核验
//! 实际构造，提示无效即退回标准反向搜索。EOD 与尾部分类不因快速路径省略。

use log::{debug, info, warn};
use sha2::{Digest, Sha256};
use std::io::{BufRead, Read};

use crate::error::{Result, TapeError};
use crate::scsi::transport::ScsiTransport;
use crate::tape::commands::{SCSI_6_TRANSFER_MAX, TapeDrive};

use super::index::{IndexLocation, LtfsIndex};
use super::label::LtfsLabel;
use super::mam::{Mam, VolumeCoherencyInfo, vcr_is_valid, vcr_matches};
use super::volume::P1_DATA_START;

#[cfg(feature = "fdb")]
mod history;
#[cfg(feature = "fdb")]
pub(crate) use history::FullHistoryHintBuilder;
#[cfg(feature = "fdb")]
pub use history::{
    FULL_HISTORY_ENTRY_BYTES, FULL_HISTORY_MANIFEST_BYTES, FullHistoryDirectory, FullHistoryEntry,
    FullHistoryManifest,
};
#[cfg(feature = "fdb")]
mod streamed;
#[cfg(feature = "fdb")]
pub(crate) use streamed::probe_empty_volume;
#[cfg(feature = "fdb")]
pub use streamed::{StreamedFullRecovery, capture_full_recovery};
#[cfg(feature = "fdb")]
mod source;
#[cfg(feature = "fdb")]
pub use source::{
    CapturedIndexSource, IndexSourceScope, ReclaimReadbackFullHead, capture_complete_index_source,
    capture_complete_index_source_with_history_hint, capture_index_source,
    capture_reclaim_preparation_index_source,
    capture_reclaim_preparation_index_source_with_history_hint, capture_recorded_index_source,
};
#[cfg(feature = "fdb")]
pub(crate) use source::{
    capture_dp_checkpoint_source, capture_recorded_construct_source,
    verify_recorded_source_constructs,
};
#[cfg(feature = "fdb")]
mod identity;
#[cfg(feature = "fdb")]
pub use identity::IndexSourceIdentity;

/// 末索引之后区域的分类（协议中的 T0—T4，另加"尚无索引的空数据区"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TailKind {
    /// T0：末索引的结束文件标记紧接 EOD。
    Complete,
    /// 分区只有标签构造、尚无任何索引且无数据（本项目 mkltfs 历史布局）。
    EmptyData,
    /// T1：末索引之后有数据记录但没有索引构造。
    UnindexedData,
    /// T2：末索引之后有文件标记 + 索引前缀，缺结束文件标记。
    TruncatedIndex,
    /// T3：末索引之后存在结构完整但自指针不符的构造。
    FakeIndex,
    /// T4：EOD 不可靠、读错或位置核对失败。
    Unknown,
}

impl TailKind {
    pub fn allows_append(self) -> bool {
        matches!(self, TailKind::Complete | TailKind::EmptyData)
    }
}

/// 经核验的索引候选。
#[derive(Debug, Clone)]
pub struct IndexCandidate {
    /// 索引第一条记录的块号（自指针 startblock）。
    pub start_block: u64,
    /// 结束文件标记的块号。
    pub end_block: u64,
    /// 该物理索引构造原文的摘要；增量重放后的内存视图不可据此建完整索引缓存。
    pub construct_sha256: [u8; 32],
    pub index: LtfsIndex,
}

/// Only the exclusive, bracketed drive takeover may pass this between
/// mount and its immediately following independent reader. Capture is
/// optional, bounded, and never replaces the physical DP/IP head reads.
#[derive(Default)]
pub(crate) struct TakeoverRecords {
    entries: Vec<(IndexEvidence, u64, Vec<u8>)>,
    reserved: usize,
}

impl TakeoverRecords {
    fn remaining(&self) -> usize {
        (8usize << 20).saturating_sub(self.reserved)
    }

    #[cfg(feature = "fdb")]
    pub(super) fn matches(&self, chain: &[IndexEvidence]) -> bool {
        !chain.is_empty()
            && chain.len() == self.entries.len()
            && chain.iter().zip(&self.entries).all(|(a, (b, _, _))| a == b)
    }
}

/// Identity of a predecessor construct read while replaying a DP delta chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IndexEvidence {
    pub generation: u64,
    pub location: IndexLocation,
    pub sha256: [u8; 32],
    pub incremental: bool,
}

#[cfg(feature = "fdb")]
pub use super::index_scratch::IndexScratchBudget;

/// 搜索预算。数值默认值仅为开发默认，正式值由 08/06 测量后确定。
#[derive(Debug, Clone)]
pub struct RecoveryBudget {
    /// Disposable proof database; owner paths use the library data directory.
    #[cfg(feature = "fdb")]
    pub index_scratch: IndexScratchBudget,
    /// 每分区反向步进（构造）次数上限。
    pub max_back_steps: u32,
    /// 单个索引构造允许读取的最大字节数。
    pub max_index_bytes: usize,
    /// 回指链核验深度上限；超出时记为"部分核验"。
    pub max_chain_len: u32,
    /// 原生回收完整核验 Full 历史；以实际头部块位置代替普通历史深度上限。
    /// 增量重放继续遵守 max_chain_len，不扩大其内存或身份格式。
    pub complete_full_history: bool,
}

impl RecoveryBudget {
    /// Complete historical Full verification for a native reclaim operation.
    pub fn with_complete_full_history(mut self) -> Self {
        self.complete_full_history = true;
        self
    }
    fn full_history_limit(&self, head_block: u64) -> u32 {
        if self.complete_full_history {
            // Every predecessor is strictly earlier. Saturation preserves a
            // finite, representable counter even for 64-bit logical blocks.
            u32::try_from(head_block).unwrap_or(u32::MAX)
        } else {
            self.max_chain_len
        }
    }
}

impl Default for RecoveryBudget {
    fn default() -> Self {
        Self {
            #[cfg(feature = "fdb")]
            index_scratch: IndexScratchBudget::default(),
            max_back_steps: 8,
            max_index_bytes: 8usize << 30,
            max_chain_len: 64,
            complete_full_history: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PartitionScan {
    pub partition: u8,
    pub eod: u64,
    pub last_index: Option<IndexCandidate>,
    pub tail: TailKind,
    /// 末索引由 VCI 快速路径直接定位（未做反向步进）。
    pub hint_used: bool,
    pub back_steps: u32,
    pub budget_exhausted: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RecoveryReport {
    pub dp: PartitionScan,
    pub ip: PartitionScan,
    pub chain_ok: bool,
    /// 是否实际遍历历史 Full 链；正常一致 Full 挂载可只核验最新双分区构造。
    pub history_checked: bool,
    /// 已核验的回指深度（不含末索引本身）。
    pub chain_depth: u32,
    /// 最新 DP Full 之后已重放的连续增量数。
    pub incremental_depth: u32,
    /// Time of the verified DP Full at the base of the current chain.
    pub last_dp_full_time: Option<String>,
    pub chain_truncated_by_budget: bool,
    /// IP 落后于 DP（允许，记为维护债务）。
    pub ip_debt: bool,
    pub append_ok: bool,
    pub append_position: Option<u64>,
    pub notes: Vec<String>,
}

impl RecoveryReport {
    /// 当前视图：DP 末索引优先，其次 IP 末索引。
    pub fn view(&self) -> Option<&IndexCandidate> {
        if self.ip_ahead() {
            return self.ip.last_index.as_ref();
        }
        self.dp.last_index.as_ref().or(self.ip.last_index.as_ref())
    }

    /// IP 末索引比 DP 新，且它的回指针正好指向 DP 末索引。这是规范定义的一致卷
    /// （§4 "consistent"：IP 末索引回指 DP 上最后一个完整索引）。IBM LTFS 在只有
    /// 元数据变化、或挂载时补写 IP 时会留下这种状态，此时视图取 IP。
    pub fn ip_ahead(&self) -> bool {
        match (&self.dp.last_index, &self.ip.last_index) {
            (Some(d), Some(i)) => {
                i.index.generation > d.index.generation
                    && if d.index.incremental {
                        i.index.previous_incremental_location == Some(d.index.self_location)
                            && i.index.previous_location == d.index.previous_location
                    } else {
                        i.index.previous_location == Some(d.index.self_location)
                    }
            }
            _ => false,
        }
    }

    /// 受限原因；`None` 表示可以发布当前视图（可读）。
    pub fn restricted_reason(&self) -> Option<String> {
        if self.dp.last_index.is_none() && self.dp.budget_exhausted {
            // DP 上可能还有未检查到的更新索引，IP 视图不能证明当前性
            return Some("DP 搜索预算耗尽，未能证明 IP 视图为最新".to_string());
        }
        if self.view().is_none() {
            return Some(if self.dp.budget_exhausted || self.ip.budget_exhausted {
                "搜索预算耗尽，未找到有效索引".to_string()
            } else {
                "两个分区都没有有效索引".to_string()
            });
        }
        if !self.chain_ok {
            return Some("DP 回指链核验失败".to_string());
        }
        if let (Some(d), Some(i)) = (&self.dp.last_index, &self.ip.last_index)
            && i.index.generation > d.index.generation
            && !self.ip_ahead()
        {
            return Some(format!(
                "IP 索引代数 {} 高于 DP 代数 {}，且 IP 回指针不指向 DP 末索引，两分区冲突",
                i.index.generation, d.index.generation
            ));
        }
        None
    }
}

// ---------- 设备原语 ----------

/// 反向跨过一个文件标记，返回该文件标记的块号；到达 BOP 返回 `None`。
fn back_fm(drive: &TapeDrive<'_>) -> Result<Option<u64>> {
    match drive.space_filemarks(-1) {
        Ok(()) => {}
        // 物理驱动器在 BOP 处返回 NO SENSE + EOM（经 finish_command 为 Ok）；
        // Holo-VTL 实测返回 ILLEGAL REQUEST 24/00。SPACE(-1 filemark) 的 CDB 是固定且
        // 合法的，这个错误只可能来自"前面已无文件标记"，按到达 BOP 处理。
        Err(TapeError::ScsiCommand {
            sense_key: 0x05,
            asc: 0x24,
            ..
        }) => {
            debug!("反向 SPACE 被拒（ILLEGAL REQUEST 24/00），按 BOP 处理");
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    let pos = drive.read_known_position()?;
    if pos.block_number == 0 {
        Ok(None)
    } else {
        Ok(Some(pos.block_number))
    }
}

/// 索引构造的流式读取结果；原始 XML 不进入整个构造大小的缓冲。
struct IndexConstruct {
    prefix: Vec<u8>,
    len: usize,
    sha256: [u8; 32],
    parsed: Option<Result<LtfsIndex>>,
}

impl IndexConstruct {
    fn len(&self) -> usize {
        self.len
    }
    fn parse(self) -> Result<LtfsIndex> {
        self.parsed
            .unwrap_or_else(|| Err(TapeError::Ltfs("构造不是索引".into())))
    }
}

/// 一个记录大小的 BufRead；完整保留设备错误，XML 错误不能遮盖 SCSI 错误。
struct ConstructReader<'a, 'd> {
    drive: &'a TapeDrive<'d>,
    strict_partition: Option<u8>,
    buf: Vec<u8>,
    offset: usize,
    available: usize,
    bytes: usize,
    max_bytes: usize,
    next: u64,
    ended: bool,
    done: bool,
    error: Option<TapeError>,
    sha: Sha256,
}

impl<'a, 'd> ConstructReader<'a, 'd> {
    fn new(
        drive: &'a TapeDrive<'d>,
        start: u64,
        block_size: usize,
        max_bytes: usize,
    ) -> Result<Self> {
        // The label is external input. Reject unsupported sizes before allocating
        // a physical record buffer; TapeDrive applies the same READ(6) bound.
        if block_size == 0 || block_size > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::LocalCapacity {
                reason: format!(
                    "索引块大小 {block_size} 超出单块预算 1..={SCSI_6_TRANSFER_MAX} 字节"
                ),
            });
        }
        Ok(Self {
            drive,
            strict_partition: None,
            buf: vec![0; block_size],
            offset: 0,
            available: 0,
            bytes: 0,
            max_bytes,
            next: start,
            ended: false,
            done: false,
            error: None,
            sha: Sha256::new(),
        })
    }

    fn next_record(&mut self) -> Result<usize> {
        let Some(partition) = self.strict_partition else {
            return self.drive.read_block(&mut self.buf);
        };
        self.drive.deferred_position(partition, self.next)?;
        let n = self.drive.deferred_read_index_record(&mut self.buf)?;
        if n != 0 && self.available != 0 && self.available != self.buf.len() {
            return Err(TapeError::ReadIntegrity("受管索引中间记录过短"));
        }
        Ok(n)
    }
}

impl BufRead for ConstructReader<'_, '_> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if self.offset == self.available && !self.done {
            match self.next_record() {
                Ok(0) => {
                    self.next += 1;
                    self.ended = true;
                    self.done = true;
                }
                Ok(n) => {
                    self.sha.update(&self.buf[..n]);
                    self.next += 1;
                    self.bytes = self
                        .bytes
                        .checked_add(n)
                        .ok_or_else(|| std::io::Error::other("构造长度溢出"))?;
                    if self.bytes > self.max_bytes {
                        self.error = Some(TapeError::LocalCapacity {
                            reason: format!("构造超过预算 {} 字节", self.max_bytes),
                        });
                        self.done = true;
                    } else {
                        self.offset = 0;
                        self.available = n;
                    }
                }
                Err(TapeError::ScsiCommand {
                    sense_key: 0x08, ..
                }) => {
                    self.done = true;
                }
                Err(e) => {
                    self.error = Some(e);
                    self.done = true;
                }
            }
        }
        if self.error.is_some() {
            return Err(std::io::Error::other("索引构造读取失败"));
        }
        Ok(&self.buf[self.offset..self.available])
    }
    fn consume(&mut self, amount: usize) {
        self.offset = (self.offset + amount).min(self.available);
    }
}
impl Read for ConstructReader<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let data = self.fill_buf()?;
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        self.consume(n);
        Ok(n)
    }
}

/// 只读重读一个已由恢复协议核验的完整索引构造，EOF 同时核对结束文件标记位置。
pub(crate) struct ConfirmedIndexReader<'a, 'd> {
    inner: ConstructReader<'a, 'd>,
    expected_next: u64,
}

impl ConfirmedIndexReader<'_, '_> {
    pub(crate) fn take_device_error(&mut self) -> Option<TapeError> {
        self.inner.error.take()
    }
}

impl Read for ConfirmedIndexReader<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(out)?;
        if n == 0 && (!self.inner.ended || self.inner.next != self.expected_next) {
            return Err(std::io::Error::other("索引构造结束文件标记位置不符"));
        }
        Ok(n)
    }
}

pub(crate) fn confirmed_index_reader<'a, 'd>(
    drive: &'a TapeDrive<'d>,
    label: &LtfsLabel,
    candidate: &IndexCandidate,
    budget: &RecoveryBudget,
) -> Result<ConfirmedIndexReader<'a, 'd>> {
    let part_char = candidate.index.self_location.partition;
    let partition = match part_char {
        'a' => 0,
        'b' => 1,
        _ => return Err(TapeError::Ltfs("索引分区代号非法".into())),
    };
    if candidate.index.incremental
        || candidate.index.materialized
        || candidate.end_block < candidate.start_block
    {
        return Err(TapeError::Ltfs(
            "不能从增量或非完整索引建立 extent 缓存".into(),
        ));
    }
    validate_candidate(&candidate.index, label, part_char, candidate.start_block)
        .map_err(|reason| TapeError::RecoveryRestricted { reason })?;
    let expected_next = candidate
        .end_block
        .checked_add(1)
        .ok_or_else(|| TapeError::Ltfs("索引结束块号溢出".into()))?;
    drive.locate(partition, candidate.start_block, true)?;
    Ok(ConfirmedIndexReader {
        inner: ConstructReader::new(
            drive,
            candidate.start_block,
            label.blocksize as usize,
            budget.max_index_bytes,
        )?,
        expected_next,
    })
}

fn read_until_fm(
    drive: &TapeDrive<'_>,
    partition: u8,
    start: u64,
    block_size: usize,
    max_bytes: usize,
) -> Result<(IndexConstruct, bool, u64)> {
    read_with_prefix(drive, partition, start, block_size, max_bytes, 512)
}

fn read_with_prefix(
    drive: &TapeDrive<'_>,
    partition: u8,
    start: u64,
    block_size: usize,
    max_bytes: usize,
    prefix_limit: usize,
) -> Result<(IndexConstruct, bool, u64)> {
    drive.locate(partition, start, true)?;
    parse_construct(
        ConstructReader::new(drive, start, block_size, max_bytes)?,
        prefix_limit,
    )
}

fn parse_construct(
    mut reader: ConstructReader<'_, '_>,
    prefix_limit: usize,
) -> Result<(IndexConstruct, bool, u64)> {
    // 前缀可跨短记录，解析时将这些字节接回流的开头。
    let mut prefix = Vec::new();
    while prefix.len() < prefix_limit {
        let data = match reader.fill_buf() {
            Ok(v) => v,
            Err(_) => break,
        };
        if data.is_empty() {
            break;
        }
        let n = data.len().min(prefix_limit - prefix.len());
        if prefix.capacity() - prefix.len() < n {
            let target = (prefix.capacity().saturating_mul(2))
                .max(prefix.len() + n)
                .min(prefix_limit);
            prefix
                .try_reserve_exact(target - prefix.len())
                .map_err(|_| TapeError::LocalCapacity {
                    reason: "挂载索引前缀缓冲不足".into(),
                })?;
        }
        prefix.extend_from_slice(&data[..n]);
        reader.consume(n);
    }
    let mut result = IndexConstruct {
        prefix,
        len: 0,
        sha256: [0; 32],
        parsed: None,
    };
    if looks_like_index(&result) {
        result.parsed = Some(LtfsIndex::parse_reader(
            std::io::Cursor::new(result.prefix.as_slice()).chain(&mut reader),
        ));
    }
    // 解析失败也读到构造边界；扫描的下一次反向步进仍有已知位置。
    while let Ok(data) = reader.fill_buf() {
        if data.is_empty() {
            break;
        }
        let n = data.len();
        reader.consume(n);
    }
    if let Some(e) = reader.error {
        return Err(e);
    }
    result.len = reader.bytes;
    result.sha256 = reader.sha.finalize().into();
    Ok((result, reader.ended, reader.next))
}

/// Re-read the exact latest DP construct after mount replay has materialized
/// its in-memory view. The returned index remains the raw on-tape delta.
pub(crate) fn verified_raw_dp_index(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    candidate: &IndexCandidate,
    budget: &RecoveryBudget,
) -> Result<LtfsIndex> {
    if candidate.index.self_location.partition != label.data_partition {
        return Err(TapeError::Ltfs("当前索引不在数据分区".into()));
    }
    let (bytes, ended, next) = read_until_fm(
        drive,
        1,
        candidate.start_block,
        label.blocksize as usize,
        budget.max_index_bytes,
    )?;
    if !ended
        || next
            != candidate
                .end_block
                .checked_add(1)
                .ok_or_else(|| TapeError::Ltfs("索引块位置溢出".into()))?
        || bytes.sha256 != candidate.construct_sha256
    {
        return Err(TapeError::Ltfs("当前介质索引构造与挂载证明不一致".into()));
    }
    let raw = bytes.parse()?;
    validate_candidate(&raw, label, label.data_partition, candidate.start_block)
        .map_err(TapeError::Ltfs)?;
    if raw.generation != candidate.index.generation
        || raw.self_location != candidate.index.self_location
        || raw.incremental != candidate.index.incremental
    {
        return Err(TapeError::Ltfs("当前介质索引身份与挂载视图不一致".into()));
    }
    Ok(raw)
}

/// Re-read a catalog-recorded DP generation from its exact physical location.
/// The digest binds the entire construct; incremental predecessors are replayed
/// only after the recorded construct itself has been verified.
#[cfg(feature = "fdb")]
pub(crate) fn verified_materialized_dp_index(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    location: IndexLocation,
    generation: u64,
    sha256: [u8; 32],
    incremental: bool,
    budget: &RecoveryBudget,
) -> Result<(LtfsIndex, Vec<IndexEvidence>)> {
    if location.partition != label.data_partition || location.start_block < P1_DATA_START {
        return Err(TapeError::Ltfs("前代索引不在数据分区".into()));
    }
    let (bytes, ended, next) = read_until_fm(
        drive,
        1,
        location.start_block,
        label.blocksize as usize,
        budget.max_index_bytes,
    )?;
    if !ended || bytes.sha256 != sha256 {
        return Err(TapeError::Ltfs("前代索引构造残缺或摘要不符".into()));
    }
    let raw = bytes.parse()?;
    validate_candidate(&raw, label, label.data_partition, location.start_block)
        .map_err(TapeError::Ltfs)?;
    if raw.generation != generation
        || raw.self_location != location
        || raw.incremental != incremental
    {
        return Err(TapeError::Ltfs("前代索引身份与 FDB 记录不符".into()));
    }
    let mut candidate = IndexCandidate {
        start_block: location.start_block,
        end_block: next
            .checked_sub(1)
            .ok_or_else(|| TapeError::Ltfs("前代索引结束块号溢出".into()))?,
        construct_sha256: sha256,
        index: raw,
    };
    let mut predecessors = Vec::new();
    if incremental {
        replay_incremental_chain_with_evidence(
            drive,
            label,
            &mut candidate,
            budget,
            None,
            |index| predecessors.push(index),
        )?;
    }
    if candidate.index.generation != generation
        || candidate.index.self_location != location
        || candidate.index.volume_uuid != label.volume_uuid
    {
        return Err(TapeError::Ltfs("前代增量重放身份不一致".into()));
    }
    Ok((candidate.index, predecessors))
}

/// Consume a catalog-recorded DP construct without retaining its XML or tree.
/// A caller's output stays provisional until the closing filemark and exact
/// whole-construct SHA-256 have been checked. `require_latest` also proves
/// that the construct ends at data-partition EOD.
#[cfg(feature = "fdb")]
pub(crate) fn with_verified_dp_construct<T>(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    location: IndexLocation,
    sha256: [u8; 32],
    budget: &RecoveryBudget,
    require_latest: bool,
    consume: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    with_verified_dp_construct_bounds(
        drive,
        label,
        location,
        sha256,
        budget,
        require_latest,
        consume,
    )
    .map(|(value, _)| value)
}

/// Return the exclusive end observed by the same SHA-verified construct read.
/// Historical XML identity alone does not fix physical record segmentation.
#[cfg(feature = "fdb")]
pub(crate) fn with_verified_dp_construct_bounds<T>(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    location: IndexLocation,
    sha256: [u8; 32],
    budget: &RecoveryBudget,
    require_latest: bool,
    consume: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<(T, u64)> {
    if location.partition != label.data_partition || location.start_block < P1_DATA_START {
        return Err(TapeError::Ltfs("FDB 索引不在数据分区".into()));
    }
    drive.locate(1, location.start_block, true)?;
    let mut reader = ConstructReader::new(
        drive,
        location.start_block,
        label.blocksize as usize,
        budget.max_index_bytes,
    )?;
    let value = match consume(&mut reader) {
        Ok(value) => value,
        Err(error) => return Err(reader.error.take().unwrap_or(error)),
    };
    if let Err(error) = std::io::copy(&mut reader, &mut std::io::sink()) {
        return Err(reader.error.take().unwrap_or(TapeError::Io(error)));
    }
    if !reader.ended || reader.sha.finalize().as_slice() != sha256 {
        return Err(TapeError::Ltfs("FDB 索引构造残缺或摘要不符".into()));
    }
    if require_latest {
        let expected_eod = reader.next;
        drive.locate_eod(1)?;
        let position = drive.read_known_position()?;
        if position.partition != 1 || position.block_number != expected_eod {
            return Err(TapeError::RecoveryRestricted {
                reason: format!(
                    "FDB 索引不是介质末索引: 构造结束块 {}，数据分区 EOD {}:{}",
                    expected_eod, position.partition, position.block_number
                ),
            });
        }
    }
    Ok((value, reader.next))
}

/// Verify an exact latest DP construct and the current IP view. Equal-generation
/// Full views must agree in all logical fields and link to the same DP head.
/// Entries spill to a disposable SQLite database with an 8 MiB page cache.
/// Incremental heads require a complete disk-backed replay to a Full baseline.
/// This is read evidence, never a clean-unmount or writable-volume verdict.
#[cfg(feature = "fdb")]
pub fn verify_dp_ip_head(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    expected: super::volume::CommittedIndexConstruct,
    budget: &RecoveryBudget,
) -> Result<Option<u64>> {
    verify_dp_ip_head_with_evidence(drive, label, expected, budget).map(|proof| proof.ip_generation)
}

/// Every replayed predecessor must additionally match the caller's durable
/// catalog evidence before any content is released.
#[cfg(feature = "fdb")]
pub(crate) struct VerifiedDpIpHead {
    /// Exact end of the latest physical construct, including Incremental.
    pub dp_eod: u64,
    pub ip_generation: Option<u64>,
    pub predecessors: Vec<super::volume::CommittedIndexConstruct>,
    /// The Full construct's exclusive close, matched to the actual DP EOD.
    pub full_dp_eod: Option<u64>,
    /// A property of the verified view, never standalone write permission.
    pub empty_unlocked: bool,
}

#[cfg(feature = "fdb")]
pub(crate) fn verify_dp_ip_head_with_evidence(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    expected: super::volume::CommittedIndexConstruct,
    budget: &RecoveryBudget,
) -> Result<VerifiedDpIpHead> {
    verify_takeover_head(drive, label, expected, budget, None)
}

#[cfg(feature = "fdb")]
pub(crate) fn verify_takeover_head(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    expected: super::volume::CommittedIndexConstruct,
    budget: &RecoveryBudget,
    capture: Option<&TakeoverRecords>,
) -> Result<VerifiedDpIpHead> {
    if expected.volume_uuid != label.volume_uuid {
        return Err(TapeError::Ltfs("FDB 索引卷身份与介质标签不符".into()));
    }
    if expected.incremental {
        return verify_incremental_dp_ip_head(drive, label, expected, budget, capture);
    }
    let comparison = super::index_equivalence::FullIndexComparison::new(&budget.index_scratch)?;
    let mut ip_data = false;
    let (dp, dp_eod) = with_verified_dp_construct_bounds(
        drive,
        label,
        expected.location,
        expected.sha256,
        budget,
        true,
        |reader| {
            LtfsIndex::scan_full_reader(std::io::BufReader::new(reader), |entry| {
                if let super::index::IndexEntry::File { node, .. } = &entry {
                    ip_data |= node
                        .extents
                        .iter()
                        .any(|extent| extent.partition == label.index_partition);
                }
                comparison.record(false, entry)
            })
        },
    )?;
    validate_candidate(
        &dp,
        label,
        label.data_partition,
        expected.location.start_block,
    )
    .map_err(TapeError::Ltfs)?;
    if dp.generation != expected.generation || dp.self_location != expected.location {
        return Err(TapeError::Ltfs("DP Full 索引身份与 FDB 记录不符".into()));
    }
    let ip_generation = verify_full_ip_view(drive, label, budget, &dp, &comparison, ip_data)?;
    Ok(VerifiedDpIpHead {
        dp_eod,
        ip_generation,
        predecessors: Vec::new(),
        full_dp_eod: Some(dp_eod),
        empty_unlocked: comparison.empty_dp()?
            && dp
                .volume_lock_state
                .as_deref()
                .is_none_or(|s| s == "unlocked"),
    })
}

#[cfg(feature = "fdb")]
fn verify_full_ip_view(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
    dp: &LtfsIndex,
    comparison: &super::index_equivalence::FullIndexComparison,
    ip_data: bool,
) -> Result<Option<u64>> {
    comparison.validate_highest_uid(false, dp.highest_file_uid)?;
    let ip = scan_ip_not_ahead(drive, label, dp.generation, budget, |entry| {
        comparison.record(true, entry)
    })?;
    if ip.is_none() && ip_data {
        return Err(TapeError::RecoveryRestricted {
            reason: "DP 仍引用 IP 数据，空 IP 构造不能作为维护债务接纳".into(),
        });
    }
    if let Some(ip) = &ip {
        comparison.validate_highest_uid(true, ip.highest_file_uid)?;
    }
    if let Some(ip) = &ip
        && ip.generation == dp.generation
    {
        if ip.previous_location != Some(dp.self_location)
            || ip.previous_incremental_location.is_some()
            || !same_streamed_logical_header(dp, ip)
        {
            return Err(TapeError::RecoveryRestricted {
                reason: "同代 DP/IP Full 索引头或根目录属性不一致".into(),
            });
        }
        comparison.require_equal()?;
    }
    Ok(ip.map(|index| index.generation))
}

#[cfg(feature = "fdb")]
fn verify_incremental_dp_ip_head(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    expected: super::volume::CommittedIndexConstruct,
    budget: &RecoveryBudget,
    capture: Option<&TakeoverRecords>,
) -> Result<VerifiedDpIpHead> {
    let replay =
        super::index_replay::IndexReplay::new(&budget.index_scratch, label.index_partition)?;
    let (head, dp_eod) = with_verified_dp_construct_bounds(
        drive,
        label,
        expected.location,
        expected.sha256,
        budget,
        true,
        |reader| {
            LtfsIndex::scan_incremental_reader_to_disk(std::io::BufReader::new(reader), |entry| {
                replay.stage(0, entry)
            })
        },
    )?;
    validate_candidate(
        &head,
        label,
        label.data_partition,
        expected.location.start_block,
    )
    .map_err(TapeError::Ltfs)?;
    if head.generation != expected.generation || head.self_location != expected.location {
        return Err(TapeError::Ltfs("DP 增量索引身份与 FDB 记录不符".into()));
    }
    verify_incremental_replay(
        drive, label, expected, budget, &replay, head, dp_eod, capture,
    )
    .map(|(proof, _)| proof)
}

#[cfg(feature = "fdb")]
fn verify_incremental_replay(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    expected: super::volume::CommittedIndexConstruct,
    budget: &RecoveryBudget,
    replay: &super::index_replay::IndexReplay,
    head: LtfsIndex,
    dp_eod: u64,
    capture: Option<&TakeoverRecords>,
) -> Result<(VerifiedDpIpHead, LtfsIndex)> {
    let (predecessors, view) = replay_captured_chain(drive, label, budget, replay, head, capture)?;
    let ip = scan_ip_not_ahead(drive, label, expected.generation, budget, |entry| {
        replay.record_ip(entry)
    })?;
    if ip.is_none() && replay.references_index_partition() {
        return Err(TapeError::RecoveryRestricted {
            reason: "DP 重放来源引用 IP 数据，空 IP 构造不能作为维护债务接纳".into(),
        });
    }
    if let Some(ip) = &ip {
        replay.validate(true, ip.highest_file_uid)?;
    }
    if let Some(ip) = &ip
        && ip.generation == expected.generation
    {
        if ip.previous_location != view.previous_location
            || ip.previous_incremental_location != Some(view.self_location)
            || !same_streamed_logical_header(&view, ip)
        {
            return Err(TapeError::RecoveryRestricted {
                reason: "同代 DP 增量重放与 IP Full 索引头或根目录不一致".into(),
            });
        }
        replay.require_equal()?;
    }
    Ok((
        VerifiedDpIpHead {
            dp_eod,
            ip_generation: ip.map(|index| index.generation),
            predecessors,
            full_dp_eod: None,
            empty_unlocked: replay.empty_dp()?
                && view
                    .volume_lock_state
                    .as_deref()
                    .is_none_or(|s| s == "unlocked"),
        },
        view,
    ))
}

#[cfg(feature = "fdb")]
fn replay_captured_chain(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
    replay: &super::index_replay::IndexReplay,
    head: LtfsIndex,
    capture: Option<&TakeoverRecords>,
) -> Result<(Vec<super::volume::CommittedIndexConstruct>, LtfsIndex)> {
    let mut chain = vec![head];
    let mut predecessors = Vec::new();
    while chain.last().unwrap().incremental {
        if predecessors.len() >= budget.max_chain_len as usize {
            return Err(TapeError::LocalCapacity {
                reason: "增量链重放预算耗尽".into(),
            });
        }
        let current = chain.last().unwrap();
        let location = current
            .previous_incremental_location
            .or(current.previous_location)
            .ok_or_else(|| TapeError::Ltfs("增量缺少基线位置".into()))?;
        if location.partition != label.data_partition
            || location.start_block < P1_DATA_START
            || location.start_block >= current.self_location.start_block
        {
            return Err(TapeError::Ltfs("增量前驱分区或方向非法".into()));
        }
        let incremental = current.previous_incremental_location.is_some();
        let emit = |entry| replay.stage(chain.len() as u32, entry);
        let scan = |reader: &mut dyn std::io::BufRead| {
            if incremental {
                LtfsIndex::scan_incremental_reader_to_disk(reader, emit)
            } else {
                LtfsIndex::scan_full_reader(reader, emit)
            }
        };
        let (prior, next, digest) = if let Some(c) = capture {
            let (evidence, end, xml) = c
                .entries
                .get(predecessors.len())
                .ok_or(TapeError::ReadIntegrity("接管前驱链缺失"))?;
            if evidence.location != location
                || evidence.incremental != incremental
                || xml.len() > budget.max_index_bytes
                || <[u8; 32]>::from(Sha256::digest(xml)) != evidence.sha256
            {
                return Err(TapeError::ReadIntegrity("接管前驱位置、类型或原文摘要不符"));
            }
            let mut cursor = std::io::Cursor::new(xml.as_slice());
            let prior = scan(&mut cursor)?;
            if cursor.position() != xml.len() as u64 || prior.generation != evidence.generation {
                return Err(TapeError::ReadIntegrity("接管前驱重放不完整或代数不符"));
            }
            (prior, *end, evidence.sha256)
        } else {
            drive.locate(1, location.start_block, true)?;
            let mut reader = ConstructReader::new(
                drive,
                location.start_block,
                label.blocksize as usize,
                budget.max_index_bytes,
            )?;
            let prior = scan(&mut reader).map_err(|error| reader.error.take().unwrap_or(error))?;
            if !reader.ended {
                return Err(TapeError::Ltfs("增量前驱构造残缺".into()));
            }
            (prior, reader.next, reader.sha.finalize().into())
        };
        if next <= location.start_block || next > current.self_location.start_block {
            return Err(TapeError::Ltfs("增量前驱构造残缺或与后继重叠".into()));
        }
        validate_candidate(&prior, label, label.data_partition, location.start_block)
            .map_err(TapeError::Ltfs)?;
        if prior.generation >= current.generation || prior.incremental != incremental {
            return Err(TapeError::Ltfs("增量前驱类型或代数不符".into()));
        }
        predecessors.push(super::volume::CommittedIndexConstruct {
            volume_uuid: prior.volume_uuid,
            generation: prior.generation,
            location: prior.self_location,
            sha256: digest,
            incremental,
        });
        chain.push(prior);
    }
    let mut view = chain.last().unwrap().clone();
    replay.load_full((chain.len() - 1) as u32, view.highest_file_uid)?;
    for id in (0..chain.len() - 1).rev() {
        // The streamed headers retain root attributes but no children. Reuse
        // the existing header/anchor/root merge rules on this bounded view.
        view = view.apply_incremental(&chain[id])?;
        replay.apply_delta(id as u32, view.highest_file_uid)?;
    }
    if let Some(records) = capture {
        if predecessors.len() != records.entries.len() {
            return Err(TapeError::ReadIntegrity("接管前驱条数与写侧不符"));
        }
        log::info!(
            "接管复用已核验前驱原文 volume={} generation={} count={} bytes={}",
            label.volume_uuid,
            view.generation,
            predecessors.len(),
            records.reserved
        );
    }
    Ok((predecessors, view))
}

// Physical back pointers have different roles: a DP Full may retain the
// preceding delta pointer; an IP Full pointing at that DP Full has none.
// Only child-free streamed/replayed headers are passed here. Entries are
// compared separately on disk, and each caller checks the physical pointers.
#[cfg(feature = "fdb")]
fn same_streamed_logical_header(a: &LtfsIndex, b: &LtfsIndex) -> bool {
    a.unknown_elements.is_empty()
        && b.unknown_elements.is_empty()
        && a.volume_uuid == b.volume_uuid
        && a.generation == b.generation
        && a.version == b.version
        && a.update_time == b.update_time
        && a.allow_policy_update == b.allow_policy_update
        && a.highest_file_uid == b.highest_file_uid
        && a.volume_lock_state == b.volume_lock_state
        && a.comment == b.comment
        && a.root == b.root
}

/// Check IP generation and construct boundaries only. Content-serving callers
/// must use `verify_dp_ip_head` for equal-generation logical view validation.
/// `None` reports only the exact empty IP opening construct. It does not prove
/// any DP construct or authorize content access by itself.
#[cfg(feature = "fdb")]
pub fn verify_ip_not_ahead(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    dp_generation: u64,
    budget: &RecoveryBudget,
) -> Result<Option<u64>> {
    scan_ip_not_ahead(drive, label, dp_generation, budget, |_| Ok(()))
        .map(|index| index.map(|index| index.generation))
}

#[cfg(feature = "fdb")]
fn scan_ip_not_ahead(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    dp_generation: u64,
    budget: &RecoveryBudget,
    emit: impl FnMut(super::index::IndexEntry) -> Result<()>,
) -> Result<Option<LtfsIndex>> {
    drive.locate_eod(0)?;
    let eod = drive.read_known_position()?;
    if eod.partition != 0 {
        return Err(TapeError::RecoveryRestricted {
            reason: format!("IP EOD 分区错误: {}", eod.partition),
        });
    }
    let end_mark = back_fm(drive)?.ok_or_else(|| TapeError::RecoveryRestricted {
        reason: "IP 末尾缺少结束文件标记".into(),
    })?;
    let start_mark = back_fm(drive)?.ok_or_else(|| TapeError::RecoveryRestricted {
        reason: "IP 末尾缺少起始文件标记".into(),
    })?;
    let start = start_mark
        .checked_add(1)
        .ok_or_else(|| TapeError::Ltfs("IP 索引起始块溢出".into()))?;
    // IP rewrite writes the opening FM before its first XML record. The
    // exact empty construct has no IP data and no complete newer IP index.
    // Every other malformed/truncated shape remains an error.
    if start_mark == P1_DATA_START - 1
        && end_mark == P1_DATA_START
        && eod.block_number == P1_DATA_START + 1
    {
        return Ok(None);
    }
    if start >= end_mark {
        return Err(TapeError::RecoveryRestricted {
            reason: "IP 末索引缺少数据记录".into(),
        });
    }
    drive.locate(0, start, true)?;
    let mut reader = ConstructReader::new(
        drive,
        start,
        label.blocksize as usize,
        budget.max_index_bytes,
    )?;
    let parsed = LtfsIndex::scan_full_reader(&mut reader, emit);
    let index = match parsed {
        Ok(index) => index,
        Err(error) => return Err(reader.error.take().unwrap_or(error)),
    };
    if !reader.ended
        || end_mark.checked_add(1) != Some(reader.next)
        || reader.next != eod.block_number
    {
        return Err(TapeError::RecoveryRestricted {
            reason: "IP 末索引边界或尾部不完整".into(),
        });
    }
    validate_candidate(&index, label, label.index_partition, start).map_err(TapeError::Ltfs)?;
    if index.incremental {
        return Err(TapeError::Ltfs("IP 末索引不是 Full 构造".into()));
    }
    if index.generation > dp_generation {
        return Err(TapeError::RecoveryRestricted {
            reason: format!(
                "IP 索引代数 {} 领先 FDB 已观察 DP 代数 {}",
                index.generation, dp_generation
            ),
        });
    }
    Ok(Some(index))
}

/// Stream a catalog-recorded Full DP construct without retaining its XML or
/// directory tree. Callers must treat emitted entries as provisional until the
/// final filemark, SHA-256 and identity checks have all succeeded.
#[cfg(feature = "fdb")]
pub(crate) fn scan_verified_full_dp_index<F>(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    location: IndexLocation,
    generation: u64,
    sha256: [u8; 32],
    budget: &RecoveryBudget,
    emit: F,
) -> Result<LtfsIndex>
where
    F: FnMut(crate::ltfs::index::IndexEntry) -> Result<()>,
{
    if location.partition != label.data_partition || location.start_block < P1_DATA_START {
        return Err(TapeError::Ltfs("Full 索引不在数据分区".into()));
    }
    drive.locate(1, location.start_block, true)?;
    let mut reader = ConstructReader::new(
        drive,
        location.start_block,
        label.blocksize as usize,
        budget.max_index_bytes,
    )?;
    let parsed = LtfsIndex::scan_full_reader(&mut reader, emit);
    let index = match parsed {
        Ok(index) => index,
        Err(error) => return Err(reader.error.take().unwrap_or(error)),
    };
    if !reader.ended || reader.sha.finalize().as_slice() != sha256 {
        return Err(TapeError::Ltfs("Full 索引构造残缺或摘要不符".into()));
    }
    validate_candidate(&index, label, label.data_partition, location.start_block)
        .map_err(TapeError::Ltfs)?;
    if index.incremental || index.generation != generation || index.self_location != location {
        return Err(TapeError::Ltfs("Full 索引身份与 FDB 记录不符".into()));
    }
    Ok(index)
}

fn looks_like_index(bytes: &IndexConstruct) -> bool {
    let head = &bytes.prefix[..bytes.prefix.len().min(512)];
    [
        b"<ltfsindex".as_slice(),
        b"<ltfsincrementalindex".as_slice(),
    ]
    .iter()
    .any(|tag| head.windows(tag.len()).any(|w| w == *tag))
}

fn validate_candidate(
    idx: &LtfsIndex,
    label: &LtfsLabel,
    part_char: char,
    start_block: u64,
) -> std::result::Result<(), String> {
    validate_index_location(
        idx,
        label.volume_uuid,
        label.data_partition,
        part_char,
        start_block,
    )
}

fn validate_index_location(
    idx: &LtfsIndex,
    volume_uuid: uuid::Uuid,
    data_partition: char,
    part_char: char,
    start_block: u64,
) -> std::result::Result<(), String> {
    if idx.incremental && part_char != data_partition {
        return Err("增量索引只允许位于 DP".into());
    }
    if idx.previous_incremental_location.is_some_and(|p| {
        p.partition != data_partition
            || (part_char == data_partition && p.start_block >= start_block)
    }) {
        return Err("增量回指分区或方向非法".into());
    }
    if idx.volume_uuid != volume_uuid {
        return Err(format!("卷 UUID 不符: {}", idx.volume_uuid));
    }
    if idx.self_location.partition != part_char || idx.self_location.start_block != start_block {
        return Err(format!(
            "自指针不符: 声明 {}@{}, 实际 {}@{}",
            idx.self_location.partition, idx.self_location.start_block, part_char, start_block
        ));
    }
    if let Some(prev) = idx.previous_location
        && prev.partition == part_char
        && prev.start_block >= start_block
    {
        return Err("回指指向自身或更后位置".to_string());
    }
    Ok(())
}

// ---------- 分区扫描 ----------

/// 标准路径：定位 EOD，反向找末索引构造，分类尾部。
pub fn scan_partition(
    drive: &TapeDrive<'_>,
    partition: u8,
    part_char: char,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
    hint: Option<u64>,
) -> Result<PartitionScan> {
    let block_size = label.blocksize as usize;
    let mut notes = Vec::new();

    drive.locate_eod(partition)?;
    let pos = drive.read_position()?;
    if pos.partition != partition as u32 {
        return Ok(PartitionScan {
            partition,
            eod: pos.block_number,
            last_index: None,
            tail: TailKind::Unknown,
            hint_used: false,
            back_steps: 0,
            budget_exhausted: false,
            notes: vec![format!(
                "READ POSITION 分区 {} 与预期 {} 不符",
                pos.partition, partition
            )],
        });
    }
    let eod = pos.block_number;
    debug!("分区 {} EOD = {}", partition, eod);

    let mut last_index: Option<IndexCandidate> = None;
    let mut back_steps = 0u32;
    let mut budget_exhausted = false;
    let mut saw_fake = false;
    let mut hint_used = false;

    // 快速路径：VCI 提示的块必须是有效索引构造 [FM][records][FM] 且自指针等于该块。
    if let Some(b) = hint {
        if b == 0 || b >= eod {
            notes.push(format!("VCI 提示块 {} 超出分区范围 (EOD {})", b, eod));
        } else {
            match read_until_fm(drive, partition, b, block_size, budget.max_index_bytes) {
                Ok((bytes, true, next)) if looks_like_index(&bytes) => {
                    let construct_sha256 = bytes.sha256;
                    match bytes.parse() {
                        Ok(idx) => match validate_candidate(&idx, label, part_char, b) {
                            Ok(()) => {
                                info!(
                                    "分区 {} VCI 快速路径命中 gen={} @ {}..{}",
                                    partition,
                                    idx.generation,
                                    b,
                                    next - 1
                                );
                                last_index = Some(IndexCandidate {
                                    start_block: b,
                                    end_block: next - 1,
                                    construct_sha256,
                                    index: idx,
                                });
                                hint_used = true;
                            }
                            Err(why) => notes.push(format!("VCI 提示 @{} 无效: {}", b, why)),
                        },
                        Err(e) => notes.push(format!("VCI 提示 @{} 解析失败: {}", b, e)),
                    }
                }
                Ok(_) => notes.push(format!("VCI 提示 @{} 不是完整索引构造", b)),
                Err(e) => notes.push(format!("VCI 提示 @{} 读取失败: {}", b, e)),
            }
            // 提示命中还不够：只有当提示索引的结束文件标记紧接 EOD 时，它才必然是末索引。
            // 否则（VCR 不随写入变化的设备，或 DP 索引已写完但 VCI 未及更新）提示之后可能还有
            // 更新的有效索引，必须退回标准反向搜索，不能漏掉已可靠提交的状态。
            // 实测依据：Holo-VTL 的 VCR（MAM 0x0009）在写入后不变化。
            if hint_used
                && let Some(c) = &last_index
                && c.end_block + 1 != eod
            {
                notes.push(format!(
                    "VCI 提示 @{} 之后仍有内容（结束于 {}，EOD {}），不采信，转标准路径",
                    c.start_block, c.end_block, eod
                ));
                last_index = None;
                hint_used = false;
            }
            if !hint_used {
                if !notes.iter().any(|n| n.contains("转标准路径")) {
                    notes.push("VCI 提示无效，转标准路径".to_string());
                }
                drive.locate(partition, eod, true)?;
            }
        }
    }

    // 相邻文件标记之间的区域交替为索引记录与数据 extent；从 EOD 反向逐区域检查。
    // `upper` 是当前区域的上界文件标记；第一次 back_fm 得到 EOD 之前的最后一个文件标记，
    // 其后的区域（upper+1 .. eod）是尾部，由 classify_tail 单独分类。
    let mut upper = if last_index.is_some() {
        None
    } else {
        back_fm(drive)?
    };
    while let Some(up) = upper {
        if back_steps >= budget.max_back_steps {
            budget_exhausted = true;
            notes.push(format!("反向步进达到预算 {}", budget.max_back_steps));
            break;
        }
        let p0 = back_fm(drive)?;
        back_steps += 1;
        let rec_start = p0.map(|p| p + 1).unwrap_or(0);
        let (bytes, ended_by_fm, next) = read_until_fm(
            drive,
            partition,
            rec_start,
            block_size,
            budget.max_index_bytes,
        )?;
        if !ended_by_fm || next != up + 1 {
            notes.push(format!("构造 [{}..{}] 边界核对失败", rec_start, up));
            saw_fake = true;
        } else if looks_like_index(&bytes) {
            let construct_sha256 = bytes.sha256;
            match bytes.parse() {
                Ok(idx) => match validate_candidate(&idx, label, part_char, rec_start) {
                    Ok(()) => {
                        info!(
                            "分区 {} 末索引 gen={} @ {}..{}",
                            partition, idx.generation, rec_start, up
                        );
                        last_index = Some(IndexCandidate {
                            start_block: rec_start,
                            end_block: up,
                            construct_sha256,
                            index: idx,
                        });
                        break;
                    }
                    Err(why) => {
                        notes.push(format!("候选 @{} 无效: {}", rec_start, why));
                        saw_fake = true;
                    }
                },
                Err(e) => {
                    notes.push(format!("候选 @{} 解析失败: {}", rec_start, e));
                    saw_fake = true;
                }
            }
        }
        match p0 {
            Some(p) => {
                drive.locate(partition, p, true)?;
                upper = Some(p);
            }
            None => break,
        }
    }

    let tail = classify_tail(
        drive,
        partition,
        &last_index,
        eod,
        block_size,
        budget,
        saw_fake,
        &mut notes,
    )?;
    if last_index.is_none() && budget_exhausted {
        notes.push("未找到末索引且预算耗尽：结论受限".to_string());
    }
    Ok(PartitionScan {
        partition,
        eod,
        last_index,
        tail,
        hint_used,
        back_steps,
        budget_exhausted,
        notes,
    })
}

#[allow(clippy::too_many_arguments)]
fn classify_tail(
    drive: &TapeDrive<'_>,
    partition: u8,
    last_index: &Option<IndexCandidate>,
    eod: u64,
    block_size: usize,
    budget: &RecoveryBudget,
    saw_fake: bool,
    notes: &mut Vec<String>,
) -> Result<TailKind> {
    let region_start = match last_index {
        Some(c) => c.end_block + 1,
        None => {
            if eod < P1_DATA_START {
                notes.push("分区短于标签构造".to_string());
                return Ok(TailKind::Unknown);
            }
            if eod == P1_DATA_START {
                return Ok(TailKind::EmptyData);
            }
            P1_DATA_START
        }
    };
    if eod == region_start {
        return Ok(TailKind::Complete);
    }
    if eod < region_start {
        notes.push(format!("EOD {} 早于末索引结束 {}", eod, region_start));
        return Ok(TailKind::Unknown);
    }
    // 区域内是否还有文件标记：有则是构造尝试，否则是纯数据尾。
    drive.locate(partition, region_start, true)?;
    match drive.space_filemarks(1) {
        // 规范：正向 SPACE 用尽文件标记时停在 EOD 并返回 BLANK CHECK 00/05。
        // 未修复的 Holo-VTL 返回 ILLEGAL REQUEST 24/00；两者都表示区域内没有文件标记。
        // 误判只会导致只读，方向安全。
        Err(TapeError::ScsiCommand {
            sense_key: 0x08, ..
        })
        | Err(TapeError::ScsiCommand {
            sense_key: 0x05,
            asc: 0x24,
            ..
        }) => {
            notes.push(format!("末索引后有 {} 个未索引对象", eod - region_start));
            Ok(TailKind::UnindexedData)
        }
        Err(e) => Err(e),
        Ok(()) => {
            let after_fm = drive.read_position()?.block_number;
            let (bytes, ended_by_fm, _) = read_until_fm(
                drive,
                partition,
                after_fm,
                block_size,
                budget.max_index_bytes,
            )?;
            if ended_by_fm || saw_fake {
                notes.push("末索引后存在自指针不符或边界异常的构造".to_string());
                Ok(TailKind::FakeIndex)
            } else if looks_like_index(&bytes) {
                notes.push(format!(
                    "末索引后有 {} 字节索引前缀且无结束文件标记",
                    bytes.len()
                ));
                Ok(TailKind::TruncatedIndex)
            } else {
                Ok(TailKind::UnindexedData)
            }
        }
    }
}

// ---------- 回指链 ----------

// EE/LE Recovery 会把同一代 Full 追加为新构造，creator/物理位置和回指改变，
// EE 还会重写 schema 版本、显式 unlocked 和 xattr 的 XML 编码。
// 只比较已知 Full schema 的逻辑值；节点内容和所有权不能变化。
fn same_full_view(a: &LtfsIndex, b: &LtfsIndex) -> bool {
    !a.incremental
        && !b.incremental
        && a.unknown_elements.is_empty()
        && b.unknown_elements.is_empty()
        && a.volume_uuid == b.volume_uuid
        && a.generation == b.generation
        && (a.version == b.version
            || (["2.4.0", "2.5.0", "2.5.1"].contains(&a.version.as_str())
                && ["2.4.0", "2.5.0", "2.5.1"].contains(&b.version.as_str())))
        && a.update_time == b.update_time
        && a.allow_policy_update == b.allow_policy_update
        && a.highest_file_uid == b.highest_file_uid
        && a.volume_lock_state.as_deref().unwrap_or("unlocked")
            == b.volume_lock_state.as_deref().unwrap_or("unlocked")
        && a.comment == b.comment
        && same_directory_view(&a.root, &b.root)
}

fn same_directory_view(a: &super::index::DirectoryNode, b: &super::index::DirectoryNode) -> bool {
    use super::index::canonical_xattrs;
    let same_attrs = |a: &[super::index::Xattr], b: &[super::index::Xattr]| match (
        canonical_xattrs(a),
        canonical_xattrs(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if a.name != b.name
        || a.meta != b.meta
        || a.delta_fields != b.delta_fields
        || !same_attrs(&a.xattrs, &b.xattrs)
        || a.files.len() != b.files.len()
        || a.subdirs.len() != b.subdirs.len()
    {
        return false;
    }
    let mut af: Vec<_> = a.files.iter().collect();
    let mut bf: Vec<_> = b.files.iter().collect();
    af.sort_by_key(|f| &f.name);
    bf.sort_by_key(|f| &f.name);
    if !af.iter().zip(bf).all(|(a, b)| {
        a.name == b.name
            && a.meta == b.meta
            && a.length == b.length
            && a.extents == b.extents
            && a.symlink == b.symlink
            && a.open_for_write == b.open_for_write
            && a.delta_fields == b.delta_fields
            && same_attrs(&a.xattrs, &b.xattrs)
    }) {
        return false;
    }
    let mut ad: Vec<_> = a.subdirs.iter().collect();
    let mut bd: Vec<_> = b.subdirs.iter().collect();
    ad.sort_by_key(|d| &d.name);
    bd.sort_by_key(|d| &d.name);
    ad.iter().zip(bd).all(|(a, b)| same_directory_view(a, b))
}

/// 沿 `previousgenerationlocation` 核验 DP 链。返回 (是否通过, 深度, 是否因预算截断)。
pub fn verify_chain(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    cand: &IndexCandidate,
    budget: &RecoveryBudget,
    notes: &mut Vec<String>,
) -> Result<(bool, u32, bool)> {
    verify_chain_inner(drive, label, cand, budget, notes, false)
}

fn verify_chain_inner(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    cand: &IndexCandidate,
    budget: &RecoveryBudget,
    notes: &mut Vec<String>,
    preserve_capacity_error: bool,
) -> Result<(bool, u32, bool)> {
    let block_size = label.blocksize as usize;
    let dp_char = label.data_partition;
    let mut prev = cand.index.previous_location;
    let mut current = std::borrow::Cow::Borrowed(&cand.index);
    let mut depth = 0u32;
    let history_limit = budget.full_history_limit(cand.index.self_location.start_block);
    while let Some(loc) = prev {
        if loc.partition != dp_char {
            // 历史版本的 commit 把回指写成 IP 位置；按规范这不是 DP 链的一环，链在此结束。
            notes.push(format!(
                "回指指向分区 {}（非 DP），链在此结束",
                loc.partition
            ));
            return Ok((true, depth, false));
        }
        if depth >= history_limit {
            notes.push(format!("链核验深度达到预算 {}", history_limit));
            return Ok((true, depth, true));
        }
        if loc.start_block >= current.self_location.start_block {
            notes.push(format!("链 @{} 未指向更早的物理构造", loc.start_block));
            return Ok((false, depth, false));
        }
        let (bytes, ended_by_fm, _) = match read_until_fm(
            drive,
            1,
            loc.start_block,
            block_size,
            budget.max_index_bytes,
        ) {
            Ok(v) => v,
            Err(error @ (TapeError::LocalCapacity { .. } | TapeError::LocalSpace { .. }))
                if preserve_capacity_error =>
            {
                return Err(error);
            }
            Err(e) => {
                notes.push(format!("链 @{} 读取失败: {}", loc.start_block, e));
                return Ok((false, depth, false));
            }
        };
        if !ended_by_fm {
            notes.push(format!("链 @{} 构造无结束文件标记", loc.start_block));
            return Ok((false, depth, false));
        }
        let idx = match bytes.parse() {
            Ok(i) => i,
            Err(e) => {
                notes.push(format!("链 @{} 解析失败: {}", loc.start_block, e));
                return Ok((false, depth, false));
            }
        };
        if let Err(why) = validate_candidate(&idx, label, dp_char, loc.start_block) {
            notes.push(format!("链 @{} 无效: {}", loc.start_block, why));
            return Ok((false, depth, false));
        }
        if idx.generation > current.generation
            || (idx.generation == current.generation && !same_full_view(&current, &idx))
        {
            notes.push(format!(
                "链 @{} 代数 {} 不低于后继 {}",
                loc.start_block, idx.generation, current.generation
            ));
            return Ok((false, depth, false));
        }
        depth += 1;
        prev = idx.previous_location;
        current = std::borrow::Cow::Owned(idx);
    }
    Ok((true, depth, false))
}

/// 增量目标必须完整回溯到其 Full 基线，再按正序原子应用；预算不足不能降级成成功。
fn replay_incremental_chain_with_evidence(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    candidate: &mut IndexCandidate,
    budget: &RecoveryBudget,
    capture: Option<&mut TakeoverRecords>,
    record: impl FnMut(IndexEvidence),
) -> Result<(u32, String)> {
    let layout = ChainLayout {
        volume: label.volume_uuid,
        partition: label.data_partition,
        block_size: label.blocksize as usize,
    };
    let (index, count, full_time) =
        materialize_chain(drive, layout, &candidate.index, budget, capture, record)?;
    candidate.index = index;
    Ok((count, full_time))
}

// The only physical inputs the predecessor reader needs. A fixed managed
// layout may be proven before the labels, but cannot stand in for them.
struct ChainLayout {
    volume: uuid::Uuid,
    partition: char,
    block_size: usize,
}

fn materialize_chain(
    drive: &TapeDrive<'_>,
    layout: ChainLayout,
    index: &LtfsIndex,
    budget: &RecoveryBudget,
    mut capture: Option<&mut TakeoverRecords>,
    mut record: impl FnMut(IndexEvidence),
) -> Result<(LtfsIndex, u32, String)> {
    let mut chain = Vec::new();
    let mut current = index.clone();
    while current.incremental {
        if chain.len() >= budget.max_chain_len as usize {
            return Err(TapeError::RecoveryRestricted {
                reason: "增量链重放预算耗尽".into(),
            });
        }
        let loc = current
            .previous_incremental_location
            .or(current.previous_location)
            .ok_or_else(|| TapeError::Ltfs("增量缺少基线位置".into()))?;
        if loc.partition != layout.partition || loc.start_block >= current.self_location.start_block
        {
            return Err(TapeError::Ltfs("增量前驱分区或方向非法".into()));
        }
        let limit = capture.as_deref().map_or(512, |c| c.remaining().max(512));
        let (mut bytes, ended, next) = read_with_prefix(
            drive,
            1,
            loc.start_block,
            layout.block_size,
            budget.max_index_bytes,
            limit,
        )?;
        if !ended {
            return Err(TapeError::Ltfs("增量前驱构造残缺".into()));
        }
        let raw = std::mem::take(&mut bytes.prefix);
        let length = bytes.len;
        let digest = bytes.sha256;
        let prior = bytes.parse()?;
        validate_index_location(
            &prior,
            layout.volume,
            layout.partition,
            layout.partition,
            loc.start_block,
        )
        .map_err(TapeError::Ltfs)?;
        if prior.generation >= current.generation
            || prior.incremental != current.previous_incremental_location.is_some()
        {
            return Err(TapeError::Ltfs("增量前驱类型或代数不符".into()));
        }
        let evidence = IndexEvidence {
            generation: prior.generation,
            location: prior.self_location,
            sha256: digest,
            incremental: prior.incremental,
        };
        if let Some(c) = capture.as_deref_mut() {
            if raw.len() == length && raw.capacity() <= c.remaining() {
                c.reserved += raw.capacity();
                c.entries.push((evidence, next, raw));
            } else {
                // A partial chain can never be used as a shortcut.
                c.entries.clear();
                capture = None;
            }
        }
        record(evidence);
        chain.push(current);
        current = prior;
    }
    let count = chain.len() as u32;
    let full_time = current.update_time.clone();
    for delta in chain.iter().rev() {
        current = current.apply_incremental(delta)?;
    }
    Ok((current, count, full_time))
}

// ---------- VCI 快速路径 ----------

/// 按 §10.3 读取介质 VCR 与两分区 VCI，返回各分区的末索引定位提示。
/// 任何读取失败或不新鲜都只产生提示缺失，不产生错误。
fn vci_hints(
    device: &dyn ScsiTransport,
    label: &LtfsLabel,
    notes: &mut Vec<String>,
) -> [Option<VolumeCoherencyInfo>; 2] {
    let vcr = match Mam::with_partition(device, 0).read_vcr() {
        Ok(Some(v)) if vcr_is_valid(&v) => v,
        Ok(Some(_)) => {
            notes.push("介质 VCR 全 0/全 1，无效".to_string());
            return [None, None];
        }
        Ok(None) => {
            notes.push("驱动器未提供 VCR 属性".to_string());
            return [None, None];
        }
        Err(e) => {
            notes.push(format!("读取 VCR 失败: {}", e));
            return [None, None];
        }
    };
    let mut hints = [None, None];
    for (p, slot) in [(0u8, 0usize), (1u8, 1usize)] {
        match Mam::with_partition(device, p).read_vci() {
            Ok(Some(vci)) => {
                if vci.volume_uuid != label.volume_uuid {
                    notes.push(format!("分区 {} VCI 卷 UUID 不符", p));
                } else if !vcr_matches(&vci.vcr, &vcr) {
                    notes.push(format!("分区 {} VCI 过期（VCR 不匹配）", p));
                } else {
                    debug!(
                        "分区 {} VCI 新鲜: gen={} block={}",
                        p, vci.generation, vci.block
                    );
                    hints[slot] = Some(vci);
                }
            }
            Ok(None) => notes.push(format!("分区 {} 无 VCI", p)),
            Err(e) => notes.push(format!("分区 {} VCI 解析失败: {}", p, e)),
        }
    }
    hints
}

// ---------- 整卷恢复 ----------

/// 执行 R2—R5 的只读核验，返回报告。调用方按 `restricted_reason()` 决定是否发布视图。
pub fn recover(
    device: &dyn ScsiTransport,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
) -> Result<RecoveryReport> {
    recover_inner(
        device,
        label,
        budget,
        true,
        false,
        None,
        None,
        |_| Ok(()),
        |_| {},
    )
}

pub(super) enum MountPreflight {
    #[cfg(feature = "fdb")]
    Reclaim(super::volume::CommittedIndexConstruct, u64),
    #[cfg(feature = "fdb")]
    CheckedHints([Option<VolumeCoherencyInfo>; 2]),
}

pub(super) fn recover_for_mount(
    device: &dyn ScsiTransport,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
    preserve_capacity_error: bool,
    preflight: Option<MountPreflight>,
    capture: Option<&mut TakeoverRecords>,
    check_ip: impl FnOnce(&PartitionScan) -> Result<()>,
    record: impl FnMut(IndexEvidence),
) -> Result<RecoveryReport> {
    recover_inner(
        device,
        label,
        budget,
        false,
        preserve_capacity_error,
        preflight,
        capture,
        check_ip,
        record,
    )
}

/// Mount after a complete reclaim capture in the same exclusive read-only
/// drive run. Read the exact DP XML for the writable tree and independently
/// confirm the trailing filemark and blank end without another EOD seek.
fn scan_captured_reclaim_dp(
    drive: &TapeDrive<'_>,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
    expected: super::volume::CommittedIndexConstruct,
    eod: u64,
) -> Result<PartitionScan> {
    let start = expected.location.start_block;
    let block_size = label.blocksize as usize;
    let (bytes, ended, next) = read_until_fm(drive, 1, start, block_size, budget.max_index_bytes)?;
    if !ended
        || next != eod
        || bytes.sha256 != expected.sha256
        || !drive.position_matches(1, eod)?
    {
        return Err(TapeError::RecoveryRestricted {
            reason: "回收目标预挂载 DP 索引或带尾与原实读证据不同".into(),
        });
    }
    let index = bytes.parse()?;
    validate_candidate(&index, label, label.data_partition, start).map_err(TapeError::Ltfs)?;
    if index.incremental || index.generation != expected.generation {
        return Err(TapeError::RecoveryRestricted {
            reason: "回收目标预挂载实读 DP 卷头改变".into(),
        });
    }
    match drive.read_block(&mut vec![0; block_size]) {
        Err(TapeError::ScsiCommand {
            status: 2,
            sense_key: 8,
            asc: 0,
            ascq: 5,
            sense,
        }) if sense.as_deref().and_then(|raw| raw.current_condition()) == Some((8, 0, 5)) => {}
        Err(error) => return Err(error),
        Ok(_) => {
            return Err(TapeError::RecoveryRestricted {
                reason: "回收目标预挂载 DP 结束文件标记后出现其他记录".into(),
            });
        }
    }
    debug!("回收目标预挂载已实读 DP 卷头与空带尾 EOD={eod}");
    Ok(PartitionScan {
        partition: 1,
        eod,
        last_index: Some(IndexCandidate {
            start_block: start,
            end_block: eod - 1,
            construct_sha256: expected.sha256,
            index,
        }),
        tail: TailKind::Complete,
        hint_used: true,
        back_steps: 0,
        budget_exhausted: false,
        notes: Vec::new(),
    })
}

/// 新鲜 VCI 与实际完整末构造共同证明当前索引的位置（§10.3），允许 IP 滞后。
/// Full 自包含；增量必须先完整重放到 Full 基线（§9.2、§9.2.13），才能省去更早的历史审计。
/// 保留两个分区的索引、EOD、自指针与追加位置核验；异常卷不使用此路径。
fn fresh_current_index(
    dp: &PartitionScan,
    ip: &PartitionScan,
    hints: &[Option<VolumeCoherencyInfo>; 2],
) -> bool {
    dp.hint_used && ip.hint_used && matching_heads(dp, ip, hints)
}

fn matching_heads(
    dp: &PartitionScan,
    ip: &PartitionScan,
    hints: &[Option<VolumeCoherencyInfo>; 2],
) -> bool {
    if dp.tail != TailKind::Complete || ip.tail != TailKind::Complete {
        return false;
    }
    match (&dp.last_index, &ip.last_index) {
        (Some(d), Some(i)) => {
            !i.index.incremental
                && !d.index.materialized
                && !i.index.materialized
                && i.index.previous_incremental_location.is_none()
                && d.index.generation >= i.index.generation
                && hints[1]
                    .as_ref()
                    .is_some_and(|h| h.generation == d.index.generation)
                && hints[0]
                    .as_ref()
                    .is_some_and(|h| h.generation == i.index.generation)
                && if d.index.generation == i.index.generation {
                    !d.index.incremental && i.index.previous_location == Some(d.index.self_location)
                } else {
                    i.index.previous_location.is_some_and(|p| {
                        p.partition == d.index.self_location.partition
                            && p.start_block < d.index.self_location.start_block
                    })
                }
        }
        _ => false,
    }
}

fn recover_inner(
    device: &dyn ScsiTransport,
    label: &LtfsLabel,
    budget: &RecoveryBudget,
    verify_history: bool,
    preserve_capacity_error: bool,
    preflight: Option<MountPreflight>,
    capture: Option<&mut TakeoverRecords>,
    check_ip: impl FnOnce(&PartitionScan) -> Result<()>,
    record: impl FnMut(IndexEvidence),
) -> Result<RecoveryReport> {
    let drive = TapeDrive::new(device);
    let drive = &drive;
    let mut notes = Vec::new();
    let (preflight_dp, hints): (Option<(super::volume::CommittedIndexConstruct, u64)>, _) =
        match preflight {
            // A managed fallback has already validated even partial fresh hints
            // against the exact FDB heads. Never replace them with a lenient read.
            #[cfg(feature = "fdb")]
            Some(MountPreflight::CheckedHints(hints)) => (None, hints),
            #[cfg(feature = "fdb")]
            Some(MountPreflight::Reclaim(head, eod)) => {
                (Some((head, eod)), vci_hints(device, label, &mut notes))
            }
            None => (None, vci_hints(device, label, &mut notes)),
        };
    // mount先读P0标签；先核验IP再扫DP，最终追加核验仍在DP，避免DP→IP→DP往返。
    // 校验集合不变：两分区的EOD、VCI候选与异常尾部仍全部检查。
    let ip = scan_partition(
        drive,
        0,
        label.index_partition,
        label,
        budget,
        hints[0].as_ref().map(|h| h.block),
    )?;
    check_ip(&ip)?;
    let mut dp = match preflight_dp {
        Some((head, eod))
            if hints[1].as_ref().is_some_and(|hint| {
                !head.incremental
                    && head.volume_uuid == label.volume_uuid
                    && head.location.partition == label.data_partition
                    && hint.generation == head.generation
                    && hint.block == head.location.start_block
            }) =>
        {
            scan_captured_reclaim_dp(drive, label, budget, head, eod)?
        }
        _ => scan_partition(
            drive,
            1,
            label.data_partition,
            label,
            budget,
            hints[1].as_ref().map(|h| h.block),
        )?,
    };

    let fresh_current = fresh_current_index(&dp, &ip, &hints);
    let replay = match &mut dp.last_index {
        Some(c) if c.index.incremental => {
            replay_incremental_chain_with_evidence(drive, label, c, budget, capture, record)
        }
        Some(c) => Ok((0, c.index.update_time.clone())),
        None => Ok((0, String::new())),
    };
    let history_checked = verify_history || !fresh_current || replay.is_err();
    let (mut chain_ok, mut chain_depth, chain_truncated) = if history_checked {
        match &dp.last_index {
            Some(c) => {
                verify_chain_inner(drive, label, c, budget, &mut notes, preserve_capacity_error)?
            }
            None => (true, 0, false),
        }
    } else {
        notes.push(
            "新鲜 VCI 与两分区末构造一致；当前视图及必要增量已核验，未审计更早 Full 链".into(),
        );
        (true, 0, false)
    };

    let mut incremental_depth = 0;
    let mut last_dp_full_time = None;
    match replay {
        Ok((depth, full_time)) => {
            last_dp_full_time = (!full_time.is_empty()).then_some(full_time);
            incremental_depth = depth;
            chain_depth += depth;
        }
        Err(e) => {
            chain_ok = false;
            notes.push(format!("增量链恢复失败: {e}"));
        }
    }
    let ip_debt = match (&dp.last_index, &ip.last_index) {
        (Some(d), Some(i)) => i.index.generation < d.index.generation,
        (Some(_), None) => true,
        _ => false,
    };
    if ip_debt {
        notes.push("IP 落后于 DP，记为维护债务".to_string());
    }

    let mut report = RecoveryReport {
        dp,
        ip,
        chain_ok,
        history_checked,
        chain_depth,
        incremental_depth,
        last_dp_full_time,
        chain_truncated_by_budget: chain_truncated,
        ip_debt,
        append_ok: false,
        append_position: None,
        notes,
    };

    // 提交会从内容区首块整段重写 IP（FM + 索引 + FM），所以：
    // - 视图里只要有文件数据放在 IP 上（IBM 的放置策略会这样做），重写就会毁掉它，必须只读；
    // - 没有 IP 数据时，IP 自身的尾部状态不影响追加安全，只要 DP 末索引完整可作视图。
    //   典型情形：上次提交在 IP 阶段失败，IP 只剩开头文件标记。
    let index_partition = label.index_partition;
    let ip_has_data = report
        .view()
        .is_some_and(|view| references_ip_data(&view.index, index_partition));
    if ip_has_data {
        report
            .notes
            .push("视图中有文件数据位于 IP，提交会重写 IP，不放行追加".to_string());
    }
    let ip_ok = report.ip.tail == TailKind::Complete
        || (report.dp.last_index.is_some() && report.dp.tail == TailKind::Complete);
    if report.restricted_reason().is_none()
        && report.dp.tail.allows_append()
        && ip_ok
        && !ip_has_data
        && report.chain_ok
    {
        check_append_position(drive, &mut report)?;
    } else {
        report.notes.push(format!(
            "不放行追加: dp_tail={:?} ip_tail={:?} chain_ok={}",
            report.dp.tail, report.ip.tail, report.chain_ok
        ));
    }
    if !report.append_ok {
        warn!("卷 {} 恢复为只读: {:?}", label.volume_uuid, report.notes);
    }
    info!(
        "卷 {} 恢复：IP gen={:?}，DP gen={:?}，DP增量={}，VCI命中(IP/DP)={}/{}，历史核验={}，历史深度={}，增量重放={}，IP维护债务={}，可追加={}",
        label.volume_uuid,
        report.ip.last_index.as_ref().map(|c| c.index.generation),
        report.dp.last_index.as_ref().map(|c| c.index.generation),
        report
            .dp
            .last_index
            .as_ref()
            .is_some_and(|c| c.index.incremental),
        report.ip.hint_used,
        report.dp.hint_used,
        report.history_checked,
        report.chain_depth,
        report.incremental_depth,
        report.ip_debt,
        report.append_ok,
    );
    Ok(report)
}

/// R5：追加位置算术核对 + LOCATE/READ POSITION 复核。不试写。
fn check_append_position(drive: &TapeDrive<'_>, report: &mut RecoveryReport) -> Result<()> {
    let expected = match &report.dp.last_index {
        Some(c) => c.end_block + 1,
        None => P1_DATA_START,
    };
    let eod = report.dp.eod;
    if eod != expected {
        report
            .notes
            .push(format!("追加位置核对失败: EOD {} ≠ 预期 {}", eod, expected));
        report.dp.tail = TailKind::Unknown;
        return Ok(());
    }
    drive.locate(1, eod, true)?;
    let pos = drive.read_position()?;
    if pos.partition != 1 || pos.block_number != eod {
        report.notes.push(format!(
            "LOCATE {} 后 READ POSITION 得到 {}@{}",
            eod, pos.partition, pos.block_number
        ));
        report.dp.tail = TailKind::Unknown;
        return Ok(());
    }
    report.append_ok = true;
    report.append_position = Some(eod);
    Ok(())
}

/// 便于调用方记录的 DP 末索引位置。
pub fn dp_index_location(report: &RecoveryReport, dp_char: char) -> Option<IndexLocation> {
    report.dp.last_index.as_ref().map(|c| IndexLocation {
        partition: dp_char,
        start_block: c.start_block,
    })
}

#[cfg(test)]
mod candidate_tests {
    use super::*;

    #[test]
    fn candidate_requires_original_volume_partition_and_block() {
        let id = uuid::Uuid::new_v4();
        let label = LtfsLabel::new(id, 'b', 64 << 10, "test".into());
        let index = LtfsIndex::empty(id, "test".into(), 'b');
        let block = index.self_location.start_block;
        validate_candidate(&index, &label, 'b', block).unwrap();
        assert!(validate_candidate(&index, &label, 'b', block + 1).is_err());
        assert!(validate_candidate(&index, &label, 'a', block).is_err());
        let other = LtfsLabel::new(uuid::Uuid::new_v4(), 'b', 64 << 10, "test".into());
        assert!(validate_candidate(&index, &other, 'b', block).is_err());
    }

    #[test]
    fn incremental_chain_must_point_back_on_the_data_partition() {
        let id = uuid::Uuid::new_v4();
        let label = LtfsLabel::new(id, 'b', 64 << 10, "test".into());
        let mut index = LtfsIndex::empty(id, "test".into(), 'b');
        index.incremental = true;
        index.self_location.start_block = 20;
        for (partition, start_block, valid) in [
            ('b', 10, true),
            ('b', 20, false),
            ('b', 21, false),
            ('a', 10, false),
        ] {
            index.previous_incremental_location = Some(IndexLocation {
                partition,
                start_block,
            });
            assert_eq!(validate_candidate(&index, &label, 'b', 20).is_ok(), valid);
        }
        index.previous_incremental_location = None;
        index.self_location.partition = 'a';
        assert!(validate_candidate(&index, &label, 'a', 20).is_err());
    }

    #[test]
    fn repeated_full_may_move_but_not_change_its_logical_view() {
        let original = LtfsIndex::empty(uuid::Uuid::new_v4(), "test".into(), 'b');
        let mut copy = original.clone();
        copy.self_location.start_block += 10;
        assert!(same_full_view(&original, &copy));
        copy.generation += 1;
        assert!(!same_full_view(&original, &copy));
        copy.generation = original.generation;
        copy.unknown_elements.push("extension".into());
        assert!(!same_full_view(&original, &copy));
    }
}

/// Point lookup for a managed Full head. FDB supplies the expected identity,
/// not a substitute for the actual XML, closing filemark or physical EOD.
/// Read the opening mark, every record and the closing mark once on the strict lane.
#[cfg(feature = "fdb")]
pub(super) fn read_managed_full_head(
    drive: &TapeDrive<'_>,
    expected: super::volume::CommittedIndexConstruct,
    vci: &VolumeCoherencyInfo,
    access: super::volume::FullHeadRead,
) -> Result<PartitionScan> {
    if expected.incremental {
        return Err(TapeError::ReadIntegrity("受管 Full 不允许增量头"));
    }
    read_managed_head(
        drive,
        expected,
        vci,
        access == super::volume::FullHeadRead::FixedPagedHome,
    )
}

#[cfg(feature = "fdb")]
fn read_managed_head(
    drive: &TapeDrive<'_>,
    expected: super::volume::CommittedIndexConstruct,
    vci: &VolumeCoherencyInfo,
    try_current_mark: bool,
) -> Result<PartitionScan> {
    use super::label::{PART_DATA, PART_INDEX};
    let start = expected.location.start_block;
    let partition = if expected.location.partition == PART_DATA {
        1
    } else if expected.location.partition == PART_INDEX {
        0
    } else {
        return Err(TapeError::ReadIntegrity("受管索引分区不同"));
    };
    if vci.volume_uuid != expected.volume_uuid
        || vci.block != start
        || vci.generation != expected.generation
        || start > u32::MAX as u64
        || start < super::volume::FIRST_INDEX_BLOCK
    {
        return Err(TapeError::ReadIntegrity("受管索引的卷、代次或位置不同"));
    }
    let mut reader = ConstructReader::new(
        drive,
        start,
        crate::tape::commands::BATCH_RECORD_BYTES,
        RecoveryBudget::default().max_index_bytes,
    )?;
    reader.strict_partition = Some(partition);
    // Never infer the position from GET length or the FDB head. Reuse the
    // strict live check only for this read, never for a write or EOD proof.
    let on_mark = partition == 1
        && try_current_mark
        && drive.deferred_position_matches(partition, start - 1)?;
    if !on_mark {
        drive.deferred_locate(partition, Some(start - 1))?;
        drive.deferred_position(partition, start - 1)?;
    }
    if drive.deferred_read_index_record(&mut reader.buf)? != 0 {
        return Err(TapeError::ReadIntegrity("受管索引缺少起始文件标记"));
    }
    let (bytes, ended, eod) = parse_construct(reader, 512)?;
    if !ended || eod <= start || bytes.sha256 != expected.sha256 {
        return Err(TapeError::ReadIntegrity("受管索引的摘要或结束文件标记不同"));
    }
    let scan = checked_managed_scan(expected, bytes.parse()?, partition, eod)?;
    drive.deferred_position(partition, eod)?;
    drive.deferred_locate(partition, None)?;
    drive.deferred_position(partition, eod)?;
    Ok(scan)
}

/// Only a controller's complete single-record observation (both marks and
/// actual EOD) can supply this envelope. The digest comes from the FDB head.
#[cfg(feature = "fdb")]
pub(super) fn retained_ip_scan(
    expected: super::volume::CommittedIndexConstruct,
    evidence: &crate::scsi::transport::RetainedHomeRead,
) -> Result<PartitionScan> {
    let xml = &evidence.ip_record;
    if expected.incremental
        || expected.location.partition != super::label::PART_INDEX
        || expected.location.start_block != super::volume::P0_INDEX_BLOCK
        || xml.is_empty()
        || xml.len() > crate::tape::commands::BATCH_RECORD_BYTES
        || <[u8; 32]>::from(Sha256::digest(xml)) != expected.sha256
    {
        return Err(TapeError::ReadIntegrity("归槽保留的 IP 记录与 FDB 不符"));
    }
    checked_managed_scan(
        expected,
        LtfsIndex::parse(xml)?,
        0,
        super::volume::P0_INDEX_BLOCK + 2,
    )
}

#[cfg(feature = "fdb")]
fn checked_managed_scan(
    expected: super::volume::CommittedIndexConstruct,
    index: LtfsIndex,
    partition: u8,
    eod: u64,
) -> Result<PartitionScan> {
    use super::label::PART_DATA;
    let start = expected.location.start_block;
    validate_index_location(
        &index,
        expected.volume_uuid,
        PART_DATA,
        expected.location.partition,
        start,
    )
    .map_err(TapeError::Ltfs)?;
    if index.incremental != expected.incremental || index.generation != expected.generation {
        return Err(TapeError::ReadIntegrity("受管原索引类型或代次不同"));
    }
    Ok(PartitionScan {
        partition,
        eod,
        last_index: Some(IndexCandidate {
            start_block: start,
            end_block: eod - 1,
            construct_sha256: expected.sha256,
            index,
        }),
        tail: TailKind::Complete,
        hint_used: true,
        back_steps: 0,
        budget_exhausted: false,
        notes: vec![],
    })
}

/// A strict DP read followed by a bounded replay. Keep the raw delta for
/// the dual-VCI check. The materialized view is not a physical construct.
#[cfg(feature = "fdb")]
pub(super) struct IncrementalHead {
    dp: PartitionScan,
    view: LtfsIndex,
    depth: u32,
    full_time: String,
    chain: Vec<IndexEvidence>,
}

#[cfg(feature = "fdb")]
impl IncrementalHead {
    pub(super) fn read(
        drive: &TapeDrive<'_>,
        head: super::volume::CommittedIndexConstruct,
        eod: u64,
        vci: &VolumeCoherencyInfo,
        budget: &RecoveryBudget,
    ) -> Result<Self> {
        use super::label::PART_DATA;
        if !head.incremental || head.location.partition != PART_DATA {
            return Err(TapeError::ReadIntegrity("归槽原增量不在 DP"));
        }
        let dp = read_managed_head(drive, head, vci, false)?;
        if dp.eod != eod {
            return Err(TapeError::ReadIntegrity("归槽增量 DP 与原追加卷尾不同"));
        }
        let delta = &dp
            .last_index
            .as_ref()
            .ok_or(TapeError::ReadIntegrity("缺少 DP 增量"))?
            .index;
        let layout = ChainLayout {
            volume: head.volume_uuid,
            partition: PART_DATA,
            block_size: crate::tape::commands::BATCH_RECORD_BYTES,
        };
        let mut chain = vec![];
        let (view, depth, full_time) =
            materialize_chain(drive, layout, delta, budget, None, |v| chain.push(v))?;
        Ok(Self {
            dp,
            view,
            depth,
            full_time,
            chain,
        })
    }

    pub(super) fn finish(
        mut self,
        ip: PartitionScan,
        hints: &[Option<VolumeCoherencyInfo>; 2],
        pending_ip: bool,
    ) -> Result<(RecoveryReport, Vec<IndexEvidence>)> {
        if !self.dp.hint_used
            || (!pending_ip && !ip.hint_used)
            || !matching_heads(&self.dp, &ip, hints)
            || self.depth == 0
            || references_ip_data(&self.view, super::label::PART_INDEX)
        {
            return Err(TapeError::ReadIntegrity("归槽原增量、保留 IP 或回指不符"));
        }
        self.dp
            .last_index
            .as_mut()
            .ok_or(TapeError::ReadIntegrity("缺少 DP 增量"))?
            .index = self.view;
        Ok((
            RecoveryReport {
                last_dp_full_time: Some(self.full_time),
                append_position: Some(self.dp.eod),
                dp: self.dp,
                ip,
                chain_ok: true,
                history_checked: false,
                chain_depth: self.depth,
                incremental_depth: self.depth,
                chain_truncated_by_budget: false,
                ip_debt: true,
                append_ok: true,
                notes: vec![],
            },
            self.chain,
        ))
    }
}

/// The caller has independently read the exact DP through its exclusive
/// EOD before switching to IP. This proof is only for finishing that copy.
#[cfg(feature = "fdb")]
pub(super) fn verified_full_pair_for_ip(
    dp: PartitionScan,
    ip: PartitionScan,
    hints: &[Option<VolumeCoherencyInfo>; 2],
) -> Result<RecoveryReport> {
    if !fresh_current_index(&dp, &ip, hints) {
        return Err(TapeError::ReadIntegrity("原 DP/IP 构造不满足同代追平条件"));
    }
    let head = dp
        .last_index
        .as_ref()
        .ok_or(TapeError::ReadIntegrity("缺少原 DP Full"))?;
    let previous = ip
        .last_index
        .as_ref()
        .ok_or(TapeError::ReadIntegrity("缺少原 IP Full"))?;
    if head.index.incremental
        || previous.index.generation >= head.index.generation
        || head.end_block.checked_add(1) != Some(dp.eod)
        || previous.end_block.checked_add(1) != Some(ip.eod)
        || references_ip_data(&head.index, previous.index.self_location.partition)
    {
        return Err(TapeError::ReadIntegrity(
            "同代追平原双分区索引或卷尾无法确认",
        ));
    }
    Ok(RecoveryReport {
        last_dp_full_time: Some(head.index.update_time.clone()),
        append_position: Some(dp.eod),
        dp,
        ip,
        chain_ok: true,
        history_checked: false,
        chain_depth: 0,
        incremental_depth: 0,
        chain_truncated_by_budget: false,
        ip_debt: true,
        append_ok: true,
        notes: vec![],
    })
}

pub(super) fn references_ip_data(index: &LtfsIndex, partition: char) -> bool {
    let mut found = false;
    index.walk_files(|_, file| {
        found |= file
            .extents
            .iter()
            .any(|extent| extent.partition == partition)
    });
    found
}
