//! 磁带机 SCSI 命令实现

use std::io::{Read, Write};

use bytes::Bytes;
use log::{debug, info};

use crate::error::{Result, TapeError};
use crate::scsi::cdb;
use crate::scsi::transport::{ScsiTransport, retry_unit_attention};

// LTO-9 首次装带可能执行最长两小时的介质优化；实机 LE 的 LOAD 同样使用7200000ms。
// IBM TS4300 Media optimization：不要用普通机械操作的五分钟限制中断初始化。
const LOAD_TIMEOUT_MS: u32 = 7_200_000;
pub(crate) const UNLOAD_TIMEOUT_MS: u32 = 300_000;

/// LOG SENSE 响应缓冲区长度（大多数 log page ≤ 8 KiB）。
const LOG_SENSE_BUF_LEN: usize = 8 * 1024;
/// REPORT DENSITY SUPPORT 响应缓冲区长度。
const REPORT_DENSITY_BUF_LEN: usize = 1024;
/// RECEIVE DIAGNOSTIC RESULTS 响应缓冲区长度。
const DIAG_RESULT_BUF_LEN: usize = 4 * 1024;
/// READ(6) / WRITE(6) transfer length 最大值（CDB 字段 24-bit）。
pub(crate) const SCSI_6_TRANSFER_MAX: usize = 0xFF_FFFF;
#[cfg(feature = "fdb")]
pub(crate) const BATCH_RECORD_BYTES: usize = 512 << 10;
#[cfg(feature = "fdb")]
pub(crate) const BATCH_RECORDS: usize = 4;
#[cfg(feature = "fdb")]
pub(crate) const MAX_BATCH_RECORDS: usize = 4 * BATCH_RECORDS;

/// A successful readback of variable-block mode on the current guarded device.
#[cfg(feature = "fdb")]
pub(crate) struct VariableBlockReadback {
    epoch: u64,
    header: u8,
}

#[cfg(feature = "fdb")]
pub(crate) fn block_mode_rejected(error: &TapeError) -> bool {
    matches!(
        error,
        TapeError::ScsiCommand { status: 2, sense_key: 5, asc, ascq: 0, sense: Some(sense) }
            if matches!(asc, 0x20 | 0x24 | 0x26)
                && sense.current_condition() == Some((5, *asc, 0))
    )
}

/// 校验 SPACE(6) 的 24-bit 有符号 count 范围。
fn ensure_space_count(count: i32) -> Result<()> {
    if !(cdb::SPACE_COUNT_MIN..=cdb::SPACE_COUNT_MAX).contains(&count) {
        return Err(TapeError::MoveFailed {
            reason: format!(
                "SPACE count {} 超出 24-bit 有符号范围 [{}, {}]",
                count,
                cdb::SPACE_COUNT_MIN,
                cdb::SPACE_COUNT_MAX
            ),
        });
    }
    Ok(())
}

/// 磁带位置信息
#[derive(Debug, Clone)]
pub struct TapePosition {
    /// 当前块号
    pub block_number: u64,
    /// 当前 partition
    pub partition: u32,
    /// 是否在 BOT（Beginning Of Tape）
    pub at_bot: bool,
    /// 是否在 EOT（End Of Tape）
    pub at_eot: bool,
}

/// 磁带机高层封装
pub struct TapeDrive<'a> {
    device: &'a dyn ScsiTransport,
}

impl<'a> TapeDrive<'a> {
    pub fn new(device: &'a dyn ScsiTransport) -> Self {
        Self { device }
    }

    /// TEST UNIT READY: 检查磁带机是否就绪
    ///
    /// LTO 驱动器在 power-on / 复位 / 介质更换后首条命令几乎一定返回
    /// UNIT ATTENTION (0x06)，该 sense 把 pending 状态清 0 后设备即可用；
    /// 因此收到 UA 后重发一次 TUR 再判定 ready 状态。
    pub fn test_unit_ready(&self) -> Result<bool> {
        match self.test_unit_ready_with_sense() {
            Ok(()) => Ok(true),
            Err(TapeError::ScsiCommand {
                sense_key: 0x02, ..
            }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn test_unit_ready_with_sense(&self) -> Result<()> {
        retry_unit_attention("TEST UNIT READY", || self.test_unit_ready_once())
    }

    /// Under a fenced claim a reset must reach the owner without a retry.
    pub(crate) fn test_unit_ready_once(&self) -> Result<()> {
        self.device
            .execute_no_data(&cdb::test_unit_ready(), 10_000)?
            .require_good()
    }

    /// REWIND: 倒带到 BOT
    pub fn rewind(&self) -> Result<()> {
        info!("倒带...");
        let cdb_bytes = cdb::rewind();
        retry_unit_attention("REWIND", || {
            self.device.execute_no_data(&cdb_bytes, 300_000)
        })?;
        info!("倒带完成");
        Ok(())
    }

    /// READ POSITION: 读取当前位置
    fn read_position_data(&self) -> Result<[u8; 20]> {
        let cdb_bytes = cdb::read_position();
        let mut buf = [0u8; 20];
        let result = retry_unit_attention("READ POSITION", || {
            self.device.execute_read(&cdb_bytes, &mut buf, 10_000)
        })?;

        if result.transferred < 20 {
            return Err(TapeError::InvalidResponse {
                expected: 20,
                actual: result.transferred,
            });
        }

        result.require_good()?;
        Ok(buf)
    }

    pub fn read_position(&self) -> Result<TapePosition> {
        Ok(Self::decode_position(self.read_position_data()?))
    }

    pub(crate) fn read_known_position(&self) -> Result<TapePosition> {
        let buf = self.read_position_data()?;
        if buf[0] & 0x06 != 0 {
            return Err(TapeError::Ltfs("驱动器未报告已知的磁带块位置".into()));
        }
        Ok(Self::decode_position(buf))
    }

    fn decode_position(buf: [u8; 20]) -> TapePosition {
        // READ POSITION Short Form（SSC-5 service action 0x00）:
        // byte 0: flags（BOP/EOP 等）
        // byte 1: 1 字节 partition number
        // bytes 4..8: First Logical Object Location（当前块号，u32 BE）
        let at_bot = (buf[0] & 0x80) != 0;
        let at_eot = (buf[0] & 0x40) != 0;
        let partition = buf[1] as u32;
        let block_number = u64::from(u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]));

        TapePosition {
            block_number,
            partition,
            at_bot,
            at_eot,
        }
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn require_exact_position(&self, partition: u8, block: u64) -> Result<()> {
        if !short_position_matches(&self.read_position_data()?, partition, block) {
            return Err(TapeError::Ltfs("批量写入后的实际分区或块位置不符".into()));
        }
        Ok(())
    }

    pub(crate) fn deferred_locate(&self, partition: u8, block: Option<u64>) -> Result<()> {
        let command = match block {
            Some(block) => cdb::locate_16(partition, block, true, false),
            None => cdb::locate_eod_16(partition),
        };
        strict_deferred_transfer(self.device.execute_no_data(&command, 600_000)?, 0)
    }

    /// Recheck actual EOD in the current partition without requesting a
    /// partition change. SPACE does not name a partition, so require both
    /// the data partition and the exact original block after it completes.
    #[cfg(feature = "fdb")]
    pub(crate) fn recheck_data_eod(&self, block: u64) -> Result<()> {
        strict_deferred_transfer(self.device.execute_no_data(&cdb::space(3, 0), 600_000)?, 0)?;
        self.deferred_position(1, block)
    }

    pub(crate) fn deferred_position(&self, partition: u8, block: u64) -> Result<()> {
        if !self.deferred_position_matches(partition, block)? {
            return Err(TapeError::ReadIntegrity("延迟正文恢复实际带位不同"));
        }
        Ok(())
    }

    /// No UA retry. Only a complete, known location can be a normal miss.
    pub(crate) fn deferred_position_matches(&self, partition: u8, block: u64) -> Result<bool> {
        let mut buf = [0u8; 20];
        strict_deferred_transfer(
            self.device
                .execute_read(&cdb::read_position(), &mut buf, 10_000)?,
            buf.len(),
        )?;
        let current =
            short_position(&buf).ok_or(TapeError::ReadIntegrity("驱动器未报告已知的磁带块位置"))?;
        Ok(current == (partition, block))
    }

    pub(crate) fn deferred_read_record(&self, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() || buf.len() > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::ReadIntegrity("延迟正文记录长度无效"));
        }
        strict_deferred_transfer(
            self.device
                .execute_read(&cdb::read_6(false, buf.len() as u32), buf, 120_000)?,
            buf.len(),
        )
    }

    /// Read an index record or a positively identified current filemark.
    pub(crate) fn deferred_read_index_record(&self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() || buf.len() > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::ReadIntegrity("延迟索引记录长度无效"));
        }
        let result =
            self.device
                .execute_read(&cdb::read_6(false, buf.len() as u32), buf, 120_000)?;
        let sense = &result.sense;
        if result.status == 2 && !sense.eom && result.valid_transfer_count() {
            if sense.filemark
                && !sense.ili
                && matches!(sense.current_condition(), Some((0, 0, 0 | 1)))
                && result.transferred == 0
            {
                return Ok(0);
            }
            if sense.ili
                && !sense.filemark
                && sense.current_condition() == Some((0, 0, 0))
                && let Some(info) = sense.information
                && info > 0
                && (info as usize) < buf.len()
                && result.transferred == buf.len() - info as usize
            {
                return Ok(result.transferred);
            }
        }
        strict_deferred_transfer(result, buf.len())?;
        Ok(buf.len())
    }

    pub(crate) fn deferred_write_record(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() || bytes.len() > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::ReadIntegrity("延迟索引记录长度无效"));
        }
        strict_deferred_transfer(
            self.device
                .execute_write(&cdb::write_6(false, bytes.len() as u32), bytes, 120_000)?,
            bytes.len(),
        )
    }

    pub(crate) fn deferred_filemark(&self, count: u32, immediate: bool) -> Result<()> {
        let command = if immediate {
            cdb::write_filemarks_immediate(count)
        } else {
            cdb::write_filemarks(count)
        };
        strict_deferred_transfer(self.device.execute_no_data(&command, 60_000)?, 0)
    }

    pub(crate) fn deferred_body_barrier(&self) -> Result<()> {
        strict_deferred_transfer(
            self.device
                .execute_no_data(&cdb::write_filemarks(0), 60_000)?,
            0,
        )
    }

    /// 用实时位置避免顺序追加之间的重复 LOCATE，不缓存设备位置。
    pub(crate) fn locate_if_needed(&self, partition: u8, block: u64) -> Result<()> {
        // SSC Short Form / IBM GA32-0928-08 Table 98：LOLU/PERR 时位置不可靠。
        // 超出 32 位目标不能与 Short Form 比较，仍执行原有 LOCATE(16)。
        if block <= u64::from(u32::MAX) {
            let buf = self.read_position_data()?;
            if short_position_matches(&buf, partition, block) {
                return Ok(());
            }
        }
        self.locate(partition, block, true)
    }

    pub(crate) fn position_matches(&self, partition: u8, block: u64) -> Result<bool> {
        Ok(short_position_matches(
            &self.read_position_data()?,
            partition,
            block,
        ))
    }

    /// Read through a small forward gap (including filemarks) instead of
    /// stopping streaming with LOCATE. IBM GA32-0928-08 Table 99 counts each
    /// filemark as one logical object. Unreliable/large/backward positions use
    /// the original LOCATE path; the final position is always confirmed.
    #[cfg(feature = "fdb")]
    pub(crate) fn read_forward_to(
        &self,
        partition: u8,
        block: u64,
        buffer: &mut [u8],
    ) -> Result<()> {
        const MAX_OBJECTS: u64 = 64;
        const MAX_BYTES: u64 = 32 << 20;
        if block <= u64::from(u32::MAX) {
            let position = self.read_position_data()?;
            if position[0] & 0x06 == 0 && position[1] == partition {
                let current = u64::from(u32::from_be_bytes(position[4..8].try_into().unwrap()));
                if current == block {
                    return Ok(());
                }
                if let Some(gap) = block.checked_sub(current)
                    && gap <= MAX_OBJECTS
                    && !buffer.is_empty()
                    && gap
                        .checked_mul(buffer.len() as u64)
                        .is_some_and(|n| n <= MAX_BYTES)
                {
                    for _ in 0..gap {
                        self.read_block(buffer)?;
                    }
                    if !short_position_matches(&self.read_position_data()?, partition, block) {
                        return Err(TapeError::Ltfs("顺序读取越过间隔后的实际位置不符".into()));
                    }
                    return Ok(());
                }
            }
        }
        self.locate(partition, block, true)
    }

    /// LOAD: 装载磁带
    pub fn load(&self) -> Result<()> {
        info!("装载磁带...");
        let cdb_bytes = cdb::load_unload(true);
        retry_unit_attention("LOAD", || {
            self.device
                .execute_no_data(&cdb_bytes, LOAD_TIMEOUT_MS)?
                .require_good()
        })?;
        info!("装载完成");
        Ok(())
    }

    /// UNLOAD: 弹出磁带
    pub fn unload(&self) -> Result<()> {
        info!("弹出磁带...");
        let cdb_bytes = cdb::load_unload(false);
        retry_unit_attention("UNLOAD", || {
            self.device
                .execute_no_data(&cdb_bytes, UNLOAD_TIMEOUT_MS)?
                .require_good()
        })?;
        info!("弹出完成");
        Ok(())
    }

    /// A durable caller handles ambiguous completion without reissuing the CDB.
    #[cfg(feature = "fdb")]
    pub(crate) fn set_threaded_once(&self, load: bool) -> Result<()> {
        let timeout = if load {
            LOAD_TIMEOUT_MS
        } else {
            UNLOAD_TIMEOUT_MS
        };
        self.device
            .execute_no_data(&cdb::load_unload(load), timeout)?
            .require_good()
    }

    /// WRITE: 写入数据块（变长模式）
    pub fn write_block(&self, data: &[u8]) -> Result<usize> {
        if data.len() > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::MoveFailed {
                reason: format!(
                    "WRITE(6) 块大小 {} 超过 24-bit 上限 {}",
                    data.len(),
                    SCSI_6_TRANSFER_MAX
                ),
            });
        }
        let cdb_bytes = cdb::write_6(false, data.len() as u32);
        let result = self.device.execute_write(&cdb_bytes, data, 120_000)?;
        debug!(
            "写入 {} 字节, 耗时 {}ms",
            result.transferred, result.duration_ms
        );
        Ok(result.transferred)
    }

    /// READ: 读取数据块（变长模式）
    pub fn read_block(&self, buf: &mut [u8]) -> Result<usize> {
        if buf.len() > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::MoveFailed {
                reason: format!(
                    "READ(6) 块大小 {} 超过 24-bit 上限 {}",
                    buf.len(),
                    SCSI_6_TRANSFER_MAX
                ),
            });
        }
        let requested = buf.len();
        let cdb_bytes = cdb::read_6(false, requested as u32);
        let result = self.device.execute_read(&cdb_bytes, buf, 120_000)?;
        // 以 sense 标志为准（st 驱动与 IBM LTFS 的做法），不单靠 residual：
        // - FILEMARK 位：读到文件标记，返回 0 字节。Holo-VTL 此时不报 residual
        //   （sg 层看起来"传输了整个缓冲区"）且 ASC/ASCQ 为 00/00，只能靠 FM 位识别。
        // - ILI + 有效的 INFORMATION：实际记录长度 = 请求长度 − INFORMATION。
        let n = if result.sense.filemark {
            0
        } else if result.sense.ili
            && let Some(info) = result.sense.information
            && info > 0
            && (info as usize) <= requested
        {
            requested - info as usize
        } else {
            result.transferred
        };
        debug!(
            "读取 {} 字节 (sg transferred={}), 耗时 {}ms",
            n, result.transferred, result.duration_ms
        );
        Ok(n)
    }

    /// MODE SENSE(10) short sequential-access block descriptor. IBM LTO
    /// reports it first, even when the allocation truncates the mode pages.
    #[cfg(feature = "fdb")]
    fn block_mode(&self) -> Result<Option<(u8, usize)>> {
        let mut data = [0; 16];
        let cdb = cdb::mode_sense_10(0x3f, 16);
        let result = match retry_unit_attention("读取驱动器块模式", || {
            self.device.execute_read(&cdb, &mut data, 30_000)
        }) {
            Err(error) if block_mode_rejected(&error) => return Ok(None),
            result => result?,
        };
        if result.status != 0 || result.transferred < 8 {
            return Err(TapeError::InvalidResponse {
                expected: 8,
                actual: result.transferred,
            });
        }
        if data[6..8] == [0, 0] {
            return Ok(None);
        }
        let declared = 2 + usize::from(u16::from_be_bytes([data[0], data[1]]));
        if result.transferred != 16 || declared < 16 || data[4] & 1 != 0 || data[6..8] != [0, 8] {
            return Err(TapeError::NotReady("驱动器块描述符不可确认".into()));
        }
        let len = u32::from_be_bytes([0, data[13], data[14], data[15]]) as usize;
        debug!(
            "驱动器块模式 record_bytes={} buffered_mode={}",
            len,
            (data[3] >> 4) & 7
        );
        Ok(Some((data[3] & 0x7f, len)))
    }

    #[cfg(feature = "fdb")]
    fn select_block_mode(&self, header: u8, size: usize) -> Result<Option<(u8, usize)>> {
        self.mode_select(&Self::block_mode_parameters(header, size), false)?;
        self.block_mode()
    }

    #[cfg(feature = "fdb")]
    fn block_mode_parameters(header: u8, size: usize) -> [u8; 16] {
        let mut parameters = [0; 16];
        parameters[3] = header;
        parameters[7] = 8;
        parameters[13..].copy_from_slice(&(size as u32).to_be_bytes()[1..]);
        parameters
    }

    /// A previous owner may have lost access between selection and restore.
    /// Call only after fencing a drive, before doing any data I/O.
    #[cfg(feature = "fdb")]
    pub(crate) fn restore_variable_blocks(&self) -> Result<()> {
        if let Some((header, size)) = self.block_mode()?
            && size != 0
        {
            self.require_variable_blocks(header)?;
        }
        Ok(())
    }

    #[cfg(feature = "fdb")]
    fn require_variable_blocks(&self, header: u8) -> Result<()> {
        if self.select_block_mode(header, 0)? != Some((header, 0)) {
            return Err(TapeError::NotReady(
                "恢复驱动器变长块模式未获回读确认".into(),
            ));
        }
        Ok(())
    }

    /// Select once for an already pinned, contiguous deferred body group.
    /// Unsupported mode is a fallback only before any body command is issued.
    #[cfg(feature = "fdb")]
    pub(crate) fn begin_deferred_fixed_group(&self) -> Result<Option<u8>> {
        let Some((header, size)) = self.block_mode()? else {
            return Ok(None);
        };
        if size != 0 {
            return Err(TapeError::NotReady("传输前的驱动器变长块模式未确认".into()));
        }
        let selected = self.select_block_mode(header, BATCH_RECORD_BYTES);
        if matches!(&selected, Ok(Some((observed, 0))) if *observed == header)
            || (selected.as_ref().is_err_and(block_mode_rejected)
                && self.block_mode()? == Some((header, 0)))
        {
            return Ok(None);
        }
        if selected? != Some((header, BATCH_RECORD_BYTES)) {
            return Err(TapeError::NotReady("驱动器固定块模式未获回读确认".into()));
        }
        Ok(Some(header))
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn finish_deferred_fixed_group(&self, header: u8) -> Result<()> {
        self.require_variable_blocks(header)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn with_fixed_batches<T>(
        &self,
        ready: impl Fn() -> Result<()>,
        transfer: impl FnOnce() -> Result<T>,
    ) -> Result<Option<T>> {
        self.with_read_session_fixed_batches(&mut None, |_, _, _, _| Ok(false), ready, transfer)
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn with_read_session_fixed_batches<T>(
        &self,
        restored: &mut Option<VariableBlockReadback>,
        try_cached_switch: impl FnOnce(u64, &[u8], &[u8], u32) -> Result<bool>,
        ready: impl Fn() -> Result<()>,
        transfer: impl FnOnce() -> Result<T>,
    ) -> Result<Option<T>> {
        let previous = restored.take();
        ready()?;
        let cached = if let Some(previous) = previous
            && self.device.session_epoch() == Some(previous.epoch)
        {
            let header = previous.header;
            let parameters = Self::block_mode_parameters(header, BATCH_RECORD_BYTES);
            let command = cdb::mode_select_10(true, false, parameters.len() as u16);
            match try_cached_switch(previous.epoch, &command, &parameters, 30_000) {
                Ok(true) => Some((header, self.block_mode())),
                Ok(false) => None,
                Err(error) if block_mode_rejected(&error) => Some((header, Err(error))),
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let (header, selected) = if let Some(cached) = cached {
            cached
        } else {
            let Some((header, size)) = self.block_mode()? else {
                return Ok(None);
            };
            if size != 0 {
                return Err(TapeError::NotReady("传输前的驱动器变长块模式未确认".into()));
            }
            ready()?;
            (header, self.select_block_mode(header, BATCH_RECORD_BYTES))
        };
        if matches!(&selected, Ok(Some((observed_header, 0))) if *observed_header == header) {
            return Ok(None);
        }
        if selected.as_ref().is_err_and(block_mode_rejected)
            && self.block_mode()? == Some((header, 0))
        {
            return Ok(None);
        }
        let result = selected.and_then(|selected| {
            if selected != Some((header, BATCH_RECORD_BYTES)) {
                return Err(TapeError::NotReady("驱动器固定块模式未获回读确认".into()));
            }
            log::info!(
                "驱动器块模式 record_bytes={} buffered_mode={} device={}",
                BATCH_RECORD_BYTES,
                (header >> 4) & 7,
                self.device.identity(),
            );
            transfer().map(Some)
        });
        if let Err(restore) = self.require_variable_blocks(header) {
            // A failed/latched guard cannot authorize restoration. The next
            // fenced owner must inspect the actual mode before data I/O.
            return Err(TapeError::NotReady(format!(
                "驱动器块模式需接管核验: {restore}，原传输错误: {:?}",
                result.as_ref().err()
            )));
        }
        if result.is_ok() {
            *restored = self
                .device
                .session_epoch()
                .map(|epoch| VariableBlockReadback { epoch, header });
        }
        result
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_write_buffer(&self, bytes: usize) {
        self.device.prepare_write_buffer(bytes);
    }

    /// WRITE(6) FIXED=1: the transfer length is the number of complete
    /// LTFS records. Any non-GOOD or short response is an unresolved write;
    /// callers must freeze the original attempt rather than retry the batch.
    #[cfg(feature = "fdb")]
    pub(crate) fn write_fixed_batch(&self, data: &[u8]) -> Result<()> {
        let records = data.len() / BATCH_RECORD_BYTES;
        if !data.len().is_multiple_of(BATCH_RECORD_BYTES)
            || !(1..=MAX_BATCH_RECORDS).contains(&records)
        {
            return Err(TapeError::Refused {
                reason: "固定块 WRITE 必须提供 1 至 16 条完整记录".into(),
            });
        }
        let cdb = cdb::write_6(true, records as u32);
        let reply = self.device.execute_write(&cdb, data, 120_000)?;
        let actual = reply.transferred;
        if reply.sense.ili || reply.sense.eom || reply.sense.filemark {
            return Err(TapeError::ScsiCommand {
                status: reply.status,
                sense_key: reply.sense.sense_key,
                asc: reply.sense.asc,
                ascq: reply.sense.ascq,
                sense: Some(Box::new(reply.sense)),
            });
        }
        reply.require_good()?;
        if actual != data.len() {
            return Err(TapeError::InvalidResponse {
                expected: data.len(),
                actual,
            });
        }
        Ok(())
    }

    /// READ(6) FIXED=1 and SILI=0. Transfer length is a record count.
    /// False means a complete current ILI, so the caller may re-position.
    #[cfg(feature = "fdb")]
    pub(crate) fn read_fixed_batch(&self, buf: &mut [u8]) -> Result<bool> {
        let records = buf.len() / BATCH_RECORD_BYTES;
        if !buf.len().is_multiple_of(BATCH_RECORD_BYTES)
            || ![BATCH_RECORDS, 2 * BATCH_RECORDS, MAX_BATCH_RECORDS].contains(&records)
        {
            return Err(TapeError::Refused {
                reason: "固定块 READ 必须提供四条、八条或十六条记录的缓冲".into(),
            });
        }
        let cdb = cdb::read_6(true, records as u32);
        let result = self.device.execute_read(&cdb, buf, 120_000)?;
        if !result.valid_transfer_count() {
            return Err(TapeError::InvalidResponse {
                expected: buf.len(),
                actual: result.transferred,
            });
        }
        let sense = result.sense;
        if result.status == 0
            && sense.sense_key == 0
            && !sense.ili
            && !sense.filemark
            && !sense.eom
            && result.transferred == buf.len()
        {
            return Ok(true);
        }
        if result.status == 2
            && sense.ili
            && !sense.filemark
            && !sense.eom
            && sense.current_condition() == Some((0, 0, 0))
            && sense
                .information
                .is_some_and(|n| (1..=records as i32).contains(&n))
        {
            return Ok(false);
        }
        if result.status == 0 {
            return Err(TapeError::InvalidResponse {
                expected: buf.len(),
                actual: result.transferred,
            });
        }
        Err(TapeError::ScsiCommand {
            status: result.status,
            sense_key: sense.sense_key,
            asc: sense.asc,
            ascq: sense.ascq,
            sense: Some(Box::new(sense)),
        })
    }

    /// WRITE FILEMARKS: 写入文件标记
    pub fn write_filemark(&self, count: u32) -> Result<()> {
        debug!("写入 {} 个 filemark", count);
        let cdb_bytes = cdb::write_filemarks(count);
        self.device.execute_no_data(&cdb_bytes, 60_000)?;
        Ok(())
    }

    /// 索引开头 FM 可缓冲；随后必须有非 IMMED 结束 FM / 屏障才能发布提交。
    pub(crate) fn write_filemark_immediate(&self, count: u32) -> Result<()> {
        debug!("缓冲写入 {} 个 filemark (IMMED)", count);
        self.device
            .execute_no_data(&cdb::write_filemarks_immediate(count), 60_000)?;
        Ok(())
    }

    /// SPACE: 向前跳过 filemarks
    pub fn space_filemarks(&self, count: i32) -> Result<()> {
        ensure_space_count(count)?;
        debug!("跳过 {} 个 filemark", count);
        let cdb_bytes = cdb::space(0x01, count);
        self.device.execute_no_data(&cdb_bytes, 300_000)?;
        Ok(())
    }

    /// SPACE: 向前跳过 blocks
    pub fn space_blocks(&self, count: i32) -> Result<()> {
        ensure_space_count(count)?;
        debug!("跳过 {} 个 block", count);
        let cdb_bytes = cdb::space(0x00, count);
        self.device.execute_no_data(&cdb_bytes, 300_000)?;
        Ok(())
    }

    /// SPACE: 定位到 End-of-Data（code=0x03, count 忽略）。
    pub fn space_to_eod(&self) -> Result<()> {
        debug!("SPACE to EOD");
        let cdb_bytes = cdb::space(0x03, 0);
        self.device.execute_no_data(&cdb_bytes, 600_000)?;
        Ok(())
    }

    /// 从 reader 流式写入磁带：按 block_size 分块，最后写 1 个 filemark。
    ///
    /// 内部只维护一个 block_size 大小的 buffer，不受源文件大小影响；
    /// 适用于任意大文件、pipe、网络流。变长块模式下最后一块允许 < block_size，
    /// 读回时 `read_block` 会返回同样的字节数。
    pub fn write_from_reader<R: Read>(&self, r: &mut R, block_size: usize) -> Result<u64> {
        if block_size == 0 || block_size > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::MoveFailed {
                reason: format!(
                    "block_size {} 越界 [1, {}]",
                    block_size, SCSI_6_TRANSFER_MAX
                ),
            });
        }
        let mut buf = vec![0u8; block_size];
        let mut written: u64 = 0;

        loop {
            // 尽量填满一个 block：std::io::Read 允许 partial read，
            // 在 EOF 之前内层循环累积到 block_size。
            let mut filled = 0;
            while filled < block_size {
                match r.read(&mut buf[filled..])? {
                    0 => break,
                    n => filled += n,
                }
            }
            if filled == 0 {
                break;
            }
            self.write_block(&buf[..filled])?;
            written += filled as u64;
            if filled < block_size {
                break;
            }
        }

        self.write_filemark(1)?;
        info!("文件写入完成: {} 字节", written);
        Ok(written)
    }

    /// LOCATE(16): 定位到指定 partition 的指定逻辑块
    pub fn locate(&self, partition: u8, block: u64, change_partition: bool) -> Result<()> {
        info!("定位到 partition={}, block={}", partition, block);
        let cdb_bytes = cdb::locate_16(partition, block, change_partition, false);
        // 大容量带上 LOCATE 可能较慢
        retry_unit_attention("LOCATE", || {
            self.device.execute_no_data(&cdb_bytes, 600_000)
        })?;
        Ok(())
    }

    /// 直接选分区并定位到 EOD，避免先回到 BOP 再向前走。
    pub(crate) fn locate_eod(&self, partition: u8) -> Result<()> {
        let cdb_bytes = cdb::locate_eod_16(partition);
        retry_unit_attention("LOCATE EOD", || {
            self.device.execute_no_data(&cdb_bytes, 600_000)
        })?;
        Ok(())
    }

    /// ERASE: 抹带
    /// long_erase=true 会抹整条带（可能数小时），false 仅抹当前位置起
    pub fn erase(&self, long_erase: bool) -> Result<()> {
        info!("抹带（long={}）...", long_erase);
        // long erase 可能需要数小时
        let timeout = if long_erase { 28_800_000 } else { 600_000 };
        let cdb_bytes = cdb::erase_6(long_erase, false);
        self.device.execute_no_data(&cdb_bytes, timeout)?;
        info!("抹带完成");
        Ok(())
    }

    /// FORMAT MEDIUM: 格式化介质
    /// format: 0=默认单 partition，1=按默认 partition 参数格式化
    pub fn format(&self, format: u8, verify: bool) -> Result<()> {
        info!("格式化介质（format={}, verify={}）...", format, verify);
        let cdb_bytes = cdb::format_medium(format, false, verify);
        // IBM GA32-0928-08 §4.2.3/§5.2.1：FORMAT 影响多个分区，
        // append-only 下须独立的 Format 授权，不能用 Current Position 代替。
        // 不关闭 append-only；授权前精确核验 BOP0，且不重试该授权。
        // 调用方仍须保持原来的显式格式化确认、介质身份和独占执行权。
        if self.append_only_mode()? {
            self.require_overwrite_position(0, 0)?;
            self.device
                .execute_no_data(&cdb::allow_overwrite_format(), 30_000)?;
        }
        retry_unit_attention("FORMAT MEDIUM", || {
            self.device.execute_no_data(&cdb_bytes, 28_800_000)
        })?;
        info!("格式化完成");
        Ok(())
    }

    /// LOG SENSE: 读取指定 log page 原始数据
    ///
    /// scratch 走栈上 8 KiB 数组，最终 `Bytes::copy_from_slice` 分配恰好
    /// `transferred` 字节的堆缓冲，避免 `BytesMut::freeze` 后底层仍保留
    /// 未使用容量。
    pub fn log_sense(&self, page_code: u8, subpage: u8) -> Result<Bytes> {
        let mut buf = [0u8; LOG_SENSE_BUF_LEN];
        let cdb_bytes = cdb::log_sense(page_code, subpage, LOG_SENSE_BUF_LEN as u16);
        let result = self.device.execute_read(&cdb_bytes, &mut buf, 30_000)?;
        if result.transferred > buf.len() {
            return Err(TapeError::InvalidResponse {
                expected: buf.len(),
                actual: result.transferred,
            });
        }
        Ok(Bytes::copy_from_slice(&buf[..result.transferred]))
    }

    /// 读取 TapeAlert（log page 0x2E），返回被触发的 flag 编号列表
    pub fn read_tape_alerts(&self) -> Result<Vec<u16>> {
        let data = self.log_sense(0x2E, 0x00)?;
        tape_alerts(&data)
    }

    /// MODE SENSE(10) device-specific header byte3 WP，IBM GA32-0928-08。
    /// 使用既有分区页；只读取，不改变介质或磁头位置。
    pub fn write_protected(&self) -> Result<bool> {
        let mut data = [0; 512];
        let result = retry_unit_attention("监控写保护", || {
            self.device
                .execute_read(&cdb::mode_sense_10(0x11, 512), &mut data, 30_000)
        })?;
        if result.transferred > data.len() {
            return Err(TapeError::InvalidResponse {
                expected: data.len(),
                actual: result.transferred,
            });
        }
        mode_write_protected(&data[..result.transferred])
    }

    /// 当前已装介质的分区数，GA32-0928-08 Table 348 byte3 + 1。
    /// 调用方先确认驱动器 ready；不采用待 FORMAT 的 MODE SELECT 参数。
    pub fn defined_partitions(&self) -> Result<u8> {
        self.test_unit_ready()?;
        let mut data = [0; 512];
        let result = retry_unit_attention("读取已定义分区", || {
            self.device
                .execute_read(&cdb::mode_sense_10(0x11, 512), &mut data, 30_000)
        })?;
        let data = data
            .get(..result.transferred)
            .ok_or(TapeError::InvalidResponse {
                expected: data.len(),
                actual: result.transferred,
            })?;
        defined_partition_count(data)
    }

    /// 查询 SSC Device Configuration Extension 10h/01h 的 WRITE MODE。
    /// 不支持此子页的旧设备沿用原写路径；截断/错误页不能猜测模式。
    pub fn append_only_mode(&self) -> Result<bool> {
        let cdb_bytes = cdb::mode_sense_10_subpage(0x10, 1, 128);
        let mut buf = [0; 128];
        let result = match retry_unit_attention("device write mode", || {
            self.device.execute_read(&cdb_bytes, &mut buf, 30_000)
        }) {
            Ok(v) => v,
            Err(TapeError::ScsiCommand {
                sense_key: 0x05,
                asc: 0x24,
                ascq: 0,
                ..
            }) => return Ok(false),
            Err(e) => return Err(e),
        };
        if result.transferred > buf.len() {
            return Err(TapeError::InvalidResponse {
                expected: buf.len(),
                actual: result.transferred,
            });
        }
        Ok(device_write_mode(&buf[..result.transferred])? == 1)
    }

    pub(crate) fn deferred_append_only_mode(&self) -> Result<bool> {
        let mut buf = [0u8; 128];
        let result = match self.device.execute_read(
            &cdb::mode_sense_10_subpage(0x10, 1, 128),
            &mut buf,
            30_000,
        ) {
            Ok(result) => result,
            Err(TapeError::ScsiCommand {
                status: 2,
                sense: Some(ref sense),
                ..
            }) if sense.current_condition() == Some((0x05, 0x24, 0))
                && !sense.filemark
                && !sense.ili
                && !sense.eom =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let count = result.transferred;
        if count > buf.len() {
            return Err(TapeError::InvalidResponse {
                expected: buf.len(),
                actual: count,
            });
        }
        strict_deferred_transfer(result, count)?;
        Ok(device_write_mode(&buf[..count])? == 1)
    }

    pub(crate) fn deferred_allow_overwrite_current(&self, partition: u8, block: u64) -> Result<()> {
        self.deferred_position(partition, block)?;
        strict_deferred_transfer(
            self.device
                .execute_no_data(&cdb::allow_overwrite_current(partition, block), 30_000)?,
            0,
        )
    }

    /// 一次位置绑定的覆盖授权；不自动重试，调用方必须先核验 PR 与位置。
    pub fn allow_overwrite_current(&self, partition: u8, block: u64) -> Result<()> {
        self.require_overwrite_position(partition, block)?;
        self.device
            .execute_no_data(&cdb::allow_overwrite_current(partition, block), 30_000)?;
        Ok(())
    }

    fn require_overwrite_position(&self, partition: u8, block: u64) -> Result<()> {
        let mut position = [0; 20];
        // 覆盖授权的定位证据：UA/复位不能被重试吞掉。
        let got = self
            .device
            .execute_read(&cdb::read_position(), &mut position, 10_000)?;
        if got.transferred < 20 {
            return Err(TapeError::InvalidResponse {
                expected: 20,
                actual: got.transferred,
            });
        }
        if !short_position_matches(&position, partition, block) {
            return Err(TapeError::InconsistentState(
                "覆盖授权前位置不精确或不匹配".into(),
            ));
        }
        Ok(())
    }

    /// MODE SELECT(10): 下发原始 mode parameter list
    pub fn mode_select(&self, parameters: &[u8], save: bool) -> Result<()> {
        let param_len = u16::try_from(parameters.len()).map_err(|_| TapeError::MoveFailed {
            reason: format!("MODE SELECT 参数 {} 字节超出 u16", parameters.len()),
        })?;
        debug!("MODE SELECT(10): {} bytes", param_len);
        let cdb_bytes = cdb::mode_select_10(true, save, param_len);
        retry_unit_attention("MODE SELECT", || {
            self.device.execute_write(&cdb_bytes, parameters, 30_000)
        })?;
        Ok(())
    }

    /// REPORT DENSITY SUPPORT: 读取设备/介质支持的 density 列表，返回原始数据
    pub fn report_density_support(&self, media_only: bool) -> Result<Bytes> {
        let mut buf = [0u8; REPORT_DENSITY_BUF_LEN];
        let cdb_bytes =
            cdb::report_density_support(media_only, false, REPORT_DENSITY_BUF_LEN as u16);
        let result = self.device.execute_read(&cdb_bytes, &mut buf, 30_000)?;
        Ok(Bytes::copy_from_slice(&buf[..result.transferred]))
    }

    /// SEND DIAGNOSTIC: 默认自检
    /// foreground=true 以 self_test_code=101b 发起前台 short self-test（阻塞至完成）；
    /// false 则用 SELF_TEST=1 触发设备默认自检（多数 LTO 驱动器为前台，但不指定具体 code）
    pub fn send_diagnostic(&self, foreground: bool) -> Result<()> {
        info!("启动自检（foreground={}）", foreground);
        let cdb_bytes = if foreground {
            cdb::send_diagnostic(0b101, false, false, 0)
        } else {
            // SELF_TEST=1 + code=0：默认自检，几乎所有设备都支持
            cdb::send_diagnostic(0, false, true, 0)
        };
        // 自检耗时可能长，给 30 min
        self.device.execute_no_data(&cdb_bytes, 1_800_000)?;
        info!("自检完成");
        Ok(())
    }

    /// RECEIVE DIAGNOSTIC RESULTS: 读取诊断结果
    pub fn receive_diagnostic_results(&self, page_code: Option<u8>) -> Result<Bytes> {
        let mut buf = [0u8; DIAG_RESULT_BUF_LEN];
        let (pcv, code) = match page_code {
            Some(p) => (true, p),
            None => (false, 0),
        };
        let cdb_bytes = cdb::receive_diagnostic_results(pcv, code, DIAG_RESULT_BUF_LEN as u16);
        let result = self.device.execute_read(&cdb_bytes, &mut buf, 30_000)?;
        Ok(Bytes::copy_from_slice(&buf[..result.transferred]))
    }

    /// 从磁带流式读取到 writer，遇 filemark / BLANK CHECK / 达到 max_size 停止。
    ///
    /// - `block_size`：单次 `READ(6)` 的 transfer 长度，应匹配写入时的块大小
    ///   （变长模式下 LTO 要求 read buffer ≥ 实际块）。
    /// - `max_size`：读取字节上限，`0` 表示不设上限（由 filemark 自然终止）。
    ///
    /// 内部只用一个 block_size 大小的 buffer 循环读写，不随磁带数据量增长。
    pub fn read_to_writer<W: Write>(
        &self,
        w: &mut W,
        block_size: usize,
        max_size: u64,
    ) -> Result<u64> {
        if block_size == 0 || block_size > SCSI_6_TRANSFER_MAX {
            return Err(TapeError::MoveFailed {
                reason: format!(
                    "block_size {} 越界 [1, {}]",
                    block_size, SCSI_6_TRANSFER_MAX
                ),
            });
        }
        let mut buf = vec![0u8; block_size];
        let mut total: u64 = 0;

        loop {
            if max_size != 0 && total >= max_size {
                break;
            }
            let want = if max_size == 0 {
                block_size
            } else {
                // 剩余空间不超 block_size，但 LTO 变长块仍要求 buffer ≥ 实际块，
                // 所以至少给一个完整 block_size；如果超限由外层 total 截断。
                let remain = max_size - total;
                if remain >= block_size as u64 {
                    block_size
                } else {
                    remain as usize
                }
            };
            match self.read_block(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    w.write_all(&buf[..n])?;
                    total += n as u64;
                }
                // BLANK CHECK (sense_key=0x08)：磁带空白区
                Err(TapeError::ScsiCommand {
                    sense_key: 0x08, ..
                }) => break,
                // FILEMARK detected (NO SENSE + asc=0x00 ascq=0x01)
                Err(TapeError::ScsiCommand {
                    sense_key: 0x00,
                    asc: 0x00,
                    ascq: 0x01,
                    ..
                }) => break,
                Err(e) => return Err(e),
            }
        }

        w.flush()?;
        info!("文件读取完成: {} 字节", total);
        Ok(total)
    }
}

/// TapeAlert may be consumed by LOG SENSE: never retry a truncated page or
/// interpret it as all-zero. A single read captures the whole advertised page.
fn tape_alerts(data: &[u8]) -> Result<Vec<u16>> {
    if data.len() < 4 {
        return Err(TapeError::InvalidResponse {
            expected: 4,
            actual: data.len(),
        });
    }
    let end = 4 + usize::from(u16::from_be_bytes([data[2], data[3]]));
    if end > data.len() {
        return Err(TapeError::InvalidResponse {
            expected: end,
            actual: data.len(),
        });
    }
    if data[0] & 0x7f != 0x2e || data[1] != 0 {
        return Err(TapeError::Ltfs("TapeAlert 页身份错误".into()));
    }
    let mut alerts = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut offset = 4;
    while offset < end {
        if end - offset < 5 {
            return Err(TapeError::InvalidResponse {
                expected: offset + 5,
                actual: end,
            });
        }
        let code = u16::from_be_bytes([data[offset], data[offset + 1]]);
        if data[offset + 3] != 1
            || data[offset + 4] > 1
            || !(1..=64).contains(&code)
            || !seen.insert(code)
        {
            return Err(TapeError::Ltfs("TapeAlert 参数编号、长度或值错误".into()));
        }
        if data[offset + 4] == 1 {
            alerts.push(code);
        }
        offset += 5;
    }
    Ok(alerts)
}

fn defined_partition_count(data: &[u8]) -> Result<u8> {
    let invalid = || TapeError::Ltfs("已定义分区页缺失、截断或字段无效".into());
    if data.len() < 8 {
        return Err(invalid());
    }
    let end = usize::from(u16::from_be_bytes([data[0], data[1]])) + 2;
    let start = 8 + usize::from(u16::from_be_bytes([data[6], data[7]]));
    let page = data.get(start..end).ok_or_else(invalid)?;
    if page.len() < 8 || page[0] & 0x7f != 0x11 {
        return Err(invalid());
    }
    let len = usize::from(page[1]) + 2;
    if len < 10 + 2 * usize::from(page[3]) || len > page.len() || page[3] > page[2] || page[3] > 3 {
        return Err(invalid());
    }
    Ok(page[3] + 1)
}

fn mode_write_protected(data: &[u8]) -> Result<bool> {
    if data.len() < 8 {
        return Err(TapeError::InvalidResponse {
            expected: 8,
            actual: data.len(),
        });
    }
    let end = 2 + usize::from(u16::from_be_bytes([data[0], data[1]]));
    if end < 8 || end > data.len() {
        return Err(TapeError::InvalidResponse {
            expected: end.max(8),
            actual: data.len(),
        });
    }
    Ok(data[3] & 0x80 != 0)
}

pub(crate) fn strict_deferred_transfer(
    result: crate::scsi::device::ScsiResult,
    expected: usize,
) -> Result<()> {
    require_strict_deferred_response(&result, expected)
}

pub(crate) fn require_strict_deferred_response(
    result: &crate::scsi::device::ScsiResult,
    expected: usize,
) -> Result<()> {
    let sense = &result.sense;
    let clean = sense.received_len() == 0 || sense.current_condition() == Some((0, 0, 0));
    // SG may normalize an invalid negative residual into a full transfer on
    // the generic READ path. A strict device position or body proof requires
    // a valid raw byte count, including after a GOOD response.
    if !clean
        || !result.valid_transfer_count()
        || sense.ili
        || sense.filemark
        || sense.eom
        || result.status != crate::scsi::sg_io::SCSI_STATUS_GOOD
    {
        return Err(TapeError::ScsiCommand {
            status: result.status,
            sense_key: sense.sense_key,
            asc: sense.asc,
            ascq: sense.ascq,
            sense: Some(Box::new(sense.clone())),
        });
    }
    if result.transferred != expected {
        return Err(TapeError::InvalidResponse {
            expected,
            actual: result.transferred,
        });
    }
    Ok(())
}

fn short_position(buf: &[u8; 20]) -> Option<(u8, u64)> {
    if buf[0] & 0x06 != 0 {
        return None;
    }
    let block = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    Some((buf[1], u64::from(block)))
}

fn short_position_matches(buf: &[u8; 20], partition: u8, block: u64) -> bool {
    short_position(buf) == Some((partition, block))
}

#[cfg(test)]
mod position_tests {
    use super::short_position_matches;

    #[test]
    fn short_position_requires_exact_unoverflowed_location_and_partition() {
        let mut buf = [0; 20];
        buf[1] = 1;
        buf[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(short_position_matches(&buf, 1, u64::from(u32::MAX)));
        assert!(!short_position_matches(&buf, 0, u64::from(u32::MAX)));
        assert!(!short_position_matches(&buf, 1, u64::from(u32::MAX) + 1));
        for flag in [0x04, 0x02, 0x06] {
            buf[0] = flag;
            assert!(!short_position_matches(&buf, 1, u64::from(u32::MAX)));
        }
        // 缓冲区字节/对象数量不精确并不意味着逻辑位置未知。
        buf[0] = 0x30;
        assert!(short_position_matches(&buf, 1, u64::from(u32::MAX)));
    }
}

/// IBM GA32-0928-08 Table347：SPF页头4字节，WRITE MODE为byte5高半字节。
fn device_write_mode(data: &[u8]) -> Result<u8> {
    if data.len() < 8 {
        return Err(TapeError::InvalidResponse {
            expected: 8,
            actual: data.len(),
        });
    }
    let offset = 8 + usize::from(u16::from_be_bytes([data[6], data[7]]));
    let page = data.get(offset..).ok_or(TapeError::InvalidResponse {
        expected: offset + 6,
        actual: data.len(),
    })?;
    if page.len() < 6 {
        return Err(TapeError::InvalidResponse {
            expected: offset + 6,
            actual: data.len(),
        });
    }
    let length = 4 + usize::from(u16::from_be_bytes([page[2], page[3]]));
    if page[0] & 0x7f != 0x50 || page[1] != 1 || length < 6 || length > page.len() {
        return Err(TapeError::Ltfs(
            "Device Configuration Extension响应页/长度非法".into(),
        ));
    }
    let mode = page[5] >> 4;
    if mode > 1 {
        return Err(TapeError::Refused {
            reason: format!("不支持的设备WRITE MODE {mode}"),
        });
    }
    Ok(mode)
}

#[cfg(test)]
mod write_mode_tests {
    use super::*;
    #[test]
    fn device_extension_write_mode_checks_truncation_page_and_reserved_modes() {
        let mut data = [0; 48];
        data[7] = 8;
        data[16] = 0xd0;
        data[17] = 1;
        data[19] = 28;
        data[21] = 0x12;
        assert_eq!(device_write_mode(&data).unwrap(), 1);
        for n in 0..48 {
            assert!(device_write_mode(&data[..n]).is_err());
        }
        data[21] = 2;
        assert_eq!(device_write_mode(&data).unwrap(), 0);
        data[21] = 0x22;
        assert!(device_write_mode(&data).is_err());
        data[16] = 0x10;
        assert!(device_write_mode(&data).is_err());
    }
}

#[cfg(test)]
mod monitor_response_tests {
    use super::*;
    use crate::scsi::device::ScsiResult;

    struct Reply(Vec<u8>);
    impl ScsiTransport for Reply {
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("监控不能发送无数据的机械命令")
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("监控不能发送写命令")
        }
        fn execute_read(&self, cdb: &[u8], out: &mut [u8], _: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], crate::scsi::cdb::opcode::LOG_SENSE);
            out[..self.0.len()].copy_from_slice(&self.0);
            Ok(ScsiResult {
                transferred: self.0.len(),
                status: 0,
                sense: crate::scsi::sense::SenseInfo::from_bytes(&[]),
                duration_ms: 0,
            })
        }
        fn identity(&self) -> &str {
            "monitor-reply"
        }
    }

    #[test]
    fn strict_position_rejects_unknown_location_and_invalid_sg_transfer() {
        struct Position {
            flags: u8,
            residual: i32,
        }
        impl ScsiTransport for Position {
            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("position verification is read-only")
            }
            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                panic!("position verification is read-only")
            }
            fn execute_read(&self, cdb: &[u8], out: &mut [u8], _: u32) -> Result<ScsiResult> {
                assert_eq!(cdb, crate::scsi::cdb::read_position());
                out[0] = self.flags;
                out[1] = 1;
                let hdr = crate::scsi::sg_io::SgIoHdr {
                    dxfer_len: out.len() as u32,
                    resid: self.residual,
                    ..Default::default()
                };
                crate::scsi::device::decode_completion(cdb, &hdr, &[], "test:position")
            }
            fn identity(&self) -> &str {
                "test:position"
            }
        }
        for (flags, residual) in [(0, -1), (0, 1), (0x02, 0), (0x04, 0)] {
            let device = Position { flags, residual };
            let drive = TapeDrive::new(&device);
            assert!(drive.deferred_position_matches(1, 0).is_err());
            assert!(drive.deferred_position(1, 0).is_err());
        }
        let device = Position {
            flags: 0,
            residual: 0,
        };
        let drive = TapeDrive::new(&device);
        assert!(drive.deferred_position_matches(1, 0).unwrap());
        assert!(!drive.deferred_position_matches(0, 0).unwrap());
        assert!(!drive.deferred_position_matches(1, 1).unwrap());
    }

    #[test]
    fn tape_alert_truncation_must_not_report_a_healthy_empty_page() {
        let complete = [0x2e, 0, 0, 10, 0, 5, 0, 1, 1, 0, 35, 0, 1, 1];
        for length in 0..complete.len() {
            let device = Reply(complete[..length].to_vec());
            assert!(
                TapeDrive::new(&device).read_tape_alerts().is_err(),
                "截断长度 {length}"
            );
        }
        let device = Reply(complete.to_vec());
        assert_eq!(TapeDrive::new(&device).read_tape_alerts().unwrap(), [5, 35]);
    }
}

#[cfg(test)]
mod monitor_parser_tests {
    use super::*;
    #[test]
    fn alerts_reject_malformed_pages_duplicates_and_reserved_values() {
        assert!(tape_alerts(&[0x2e, 0, 0, 0]).unwrap().is_empty());
        for data in [
            vec![0x2d, 0, 0, 0],
            vec![0x6e, 0, 0, 0],
            vec![0x2e, 1, 0, 0],
            vec![0x2e, 0, 0, 5, 0, 0, 0, 1, 0],
            vec![0x2e, 0, 0, 5, 0, 65, 0, 1, 0],
            vec![0x2e, 0, 0, 5, 0, 1, 0, 2, 0],
            vec![0x2e, 0, 0, 5, 0, 1, 0, 1, 2],
            vec![0x2e, 0, 0, 10, 0, 1, 0, 1, 1, 0, 1, 0, 1, 0],
        ] {
            assert!(tape_alerts(&data).is_err(), "{data:?}");
        }
        assert!(
            tape_alerts(&[0x2e, 0, 0, 5, 0, 1, 0, 1, 0])
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn wp_is_mode_sense_ten_byte_header_not_six_byte_offset() {
        let mut data = [0, 6, 0x80, 0, 0, 0, 0, 0];
        assert!(!mode_write_protected(&data).unwrap());
        data[3] = 0x80;
        assert!(mode_write_protected(&data).unwrap());
        for len in 0..8 {
            assert!(mode_write_protected(&data[..len]).is_err());
        }
        data[1] = 7;
        assert!(mode_write_protected(&data).is_err());
        data[1] = 0;
        assert!(mode_write_protected(&data).is_err());
    }
}

#[cfg(test)]
mod partition_count_tests {
    use super::defined_partition_count;
    #[test]
    fn defined_partition_count_checks_header_page_and_descriptors() {
        let mut v = vec![
            0, 22, 0, 0, 0, 0, 0, 0, 0x11, 14, 3, 1, 0x3c, 3, 0x19, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert_eq!(defined_partition_count(&v).unwrap(), 2);
        for end in 0..v.len() {
            assert!(defined_partition_count(&v[..end]).is_err());
        }
        v[11] = 0;
        assert_eq!(defined_partition_count(&v).unwrap(), 1);
        v[11] = 4;
        assert!(defined_partition_count(&v).is_err());
        v[11] = 1;
        v[8] = 0x51;
        assert!(defined_partition_count(&v).is_err());
        v[8] = 0x11;
        v[7] = 255;
        assert!(defined_partition_count(&v).is_err());
    }
}
