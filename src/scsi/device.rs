//! SCSI 通用设备封装，通过 SG_IO ioctl 发送原始 CDB

use std::fs::OpenOptions;
use std::os::unix::io::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use log::{debug, warn};

use crate::error::{Result, TapeError};
use crate::scsi::sense::SenseInfo;
use crate::scsi::sg_io::{
    SCSI_STATUS_BUSY, SCSI_STATUS_CHECK_CONDITION, SCSI_STATUS_GOOD,
    SCSI_STATUS_RESERVATION_CONFLICT, SCSI_STATUS_TASK_SET_FULL, SG_DXFER_FROM_DEV, SG_DXFER_NONE,
    SG_DXFER_TO_DEV, SG_FLAG_DIRECT_IO, SG_INFO_DIRECT_IO, SG_INFO_DIRECT_IO_MASK,
    SG_INFO_MIXED_IO, SgIoHdr,
};

/// 数据传输方向
#[derive(Debug, Clone, Copy)]
pub enum Direction {
    /// 无数据传输
    None,
    /// 从设备读取
    FromDevice,
    /// 写入设备
    ToDevice,
}

/// SCSI 命令执行结果
#[derive(Debug)]
pub struct ScsiResult {
    /// SCSI 状态码
    pub status: u8,
    /// Sense 数据
    pub sense: SenseInfo,
    /// 实际传输的字节数
    pub transferred: usize,
    /// 命令耗时（毫秒）
    pub duration_ms: u32,
}

impl ScsiResult {
    // READ can report filemarks via CHECK CONDITION. Only commands that
    // require GOOD to establish device state should opt in.
    pub(crate) fn require_good(self) -> Result<()> {
        self.into_good().map(drop)
    }

    pub(crate) fn into_good(self) -> Result<Self> {
        if self.status == SCSI_STATUS_GOOD {
            return Ok(self);
        }
        Err(TapeError::ScsiCommand {
            status: self.status,
            sense_key: self.sense.sense_key,
            asc: self.sense.asc,
            ascq: self.sense.ascq,
            sense: Some(Box::new(self.sense)),
        })
    }

    /// Strict proofs must use an in-range SG residual, even if legacy command
    /// handling normalized it into an apparently usable transfer length.
    pub(crate) fn valid_transfer_count(&self) -> bool {
        self.sense.sg_completion().is_none_or(|sg| {
            sg.reported_transferred().map(|bytes| bytes as usize) == Some(self.transferred)
        })
    }

    pub(crate) fn good_transfer(self, capacity: usize) -> Result<usize> {
        let actual = self.transferred;
        self.require_good()?;
        if actual > capacity {
            return Err(TapeError::InvalidResponse {
                expected: capacity,
                actual,
            });
        }
        Ok(actual)
    }
}

/// 本句柄请求直接 I/O 后内核报告的结果；只统计已返回的命令。
#[derive(Debug, Default, Clone, Copy)]
pub struct IoCounts {
    pub direct: u64,
    pub mixed: u64,
    pub indirect: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DirectIoStats {
    pub read: IoCounts,
    pub write: IoCounts,
}

/// SCSI 通用设备
pub struct ScsiDevice {
    pub(crate) opened_fc_target: Option<u64>,
    pub(crate) opened_non_fc: bool,
    fd: OwnedFd,
    path: String,
    direct: [AtomicU64; 2],
    mixed: [AtomicU64; 2],
    indirect: [AtomicU64; 2],
    // Largest SG reserve requested on this fd, protected by the same lock
    // that serializes synchronous SG_IO. Failed growth is attempted once.
    command: Mutex<usize>,
    failed: AtomicBool,
    session_epoch: AtomicU64,
}

/// 只给内部诊断使用。保留本次 ioctl 的返回值，不存储缓冲区指针。
#[derive(Debug, serde::Serialize)]
pub(super) struct RawCompletion {
    pub status: u8,
    pub masked_status: u8,
    pub msg_status: u8,
    pub host_status: u16,
    pub driver_status: u16,
    pub info: u32,
    pub duration_ms: u32,
    pub sb_len_wr: u8,
    pub sense_bytes: Vec<u8>,
    pub resid: i32,
    pub requested_len: u32,
}

impl RawCompletion {
    fn from_header(hdr: &SgIoHdr, sense_buf: &[u8], requested_len: u32) -> Self {
        let sense_len = usize::from(hdr.sb_len_wr).min(sense_buf.len());
        Self {
            status: hdr.status,
            masked_status: hdr.masked_status,
            msg_status: hdr.msg_status,
            host_status: hdr.host_status,
            driver_status: hdr.driver_status,
            info: hdr.info,
            duration_ms: hdr.duration,
            sb_len_wr: hdr.sb_len_wr,
            sense_bytes: sense_buf[..sense_len].to_vec(),
            resid: hdr.resid,
            requested_len,
        }
    }
}

pub(super) struct ReadOnlyCapture(ScsiDevice);

impl ReadOnlyCapture {
    pub(super) fn fd(&self) -> BorrowedFd<'_> {
        self.0.fd.as_fd()
    }

    pub(super) fn read_capture(
        &self,
        cdb: &[u8],
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> (Option<RawCompletion>, Result<ScsiResult>) {
        let mut raw = None;
        let result = self.0.execute_raw_inner(
            cdb,
            Direction::FromDevice,
            buf.as_mut_ptr() as u64,
            buf.len(),
            timeout_ms,
            Some(&mut raw),
        );
        (raw, result)
    }
}

// Identity probes only transfer small replies. Leave the kernel default
// alone until a data command needs a larger buffer on this same fd.
const SMALL_TRANSFER_BYTES: usize = 32 << 10;
const INITIAL_RESERVE_BYTES: usize = 1 << 20;

fn prepare_transfer_buffer(attempted: &mut usize, transfer: usize, configure: impl FnOnce(usize)) {
    if *attempted == 0 && transfer > SMALL_TRANSFER_BYTES {
        configure(INITIAL_RESERVE_BYTES);
        *attempted = INITIAL_RESERVE_BYTES;
    }
}

#[cfg(feature = "fdb")]
const MAX_WRITE_RESERVE_BYTES: usize = 8 << 20;

/// 仅在无在途命令且持有命令互斥时配置。预留不足仍由 sg 选择映射方式。
fn configure_reserved_buffer(fd: &OwnedFd, path: &str, bytes: usize) {
    let requested = bytes as i32;
    // SAFETY: fd 在本调用期间由 OwnedFd 保持有效；内核同步读取一个有效的 int，
    // 不保留此指针。调用方保证无并发命令、mmap 或在途 DMA。
    if let Err(e) = unsafe { crate::scsi::sg_io::sg_set_reserved_size(fd.as_raw_fd(), &requested) }
    {
        warn!("{}: SG 预留缓冲申请失败，继续使用内核间接分配: {}", path, e);
    }
    let mut actual: i32 = 0;
    // SAFETY: 同上；actual 为完整、可写且存活至 ioctl 返回的 int。
    match unsafe { crate::scsi::sg_io::sg_get_reserved_size(fd.as_raw_fd(), &mut actual) } {
        Ok(_) if actual >= requested => {
            if bytes > INITIAL_RESERVE_BYTES {
                log::info!(
                    "{}: SG 写入预留缓冲 requested={} actual={}",
                    path,
                    bytes,
                    actual
                );
            } else {
                debug!("{}: SG 预留缓冲 {} 字节", path, actual);
            }
        }
        Ok(_) => warn!(
            "{}: SG 预留缓冲 {} 字节，小于申请的 {}，实际映射以 SG_IO 返回为准",
            path, actual, requested
        ),
        Err(e) => warn!("{}: SG 预留缓冲回读失败，继续使用内核间接分配: {}", path, e),
    }
}

impl ScsiDevice {
    /// 读取已打开的 sg 文件描述符所对应的 H:C:T:L。
    pub(crate) fn scsi_address(&self) -> Result<String> {
        let mut id = super::sg_io::SgScsiId::default();
        // SG_GET_SCSI_ID writes a fixed-size sg_scsi_id into this live buffer.
        unsafe { super::sg_io::sg_get_scsi_id(self.fd.as_raw_fd(), &mut id)? };
        Ok(format!(
            "{}:{}:{}:{}",
            id.host, id.channel, id.target, id.lun
        ))
    }

    /// 打开 SCSI 通用设备（/dev/sg*）。
    pub fn open(path: &str) -> Result<Self> {
        // 非阻塞打开：别的进程以 O_EXCL 持有该 sg 节点时（IBM LTFS 对它自己的驱动器就是这样），
        // 阻塞式 open 会在内核 sg_open/open_wait 里无限等待。O_NONBLOCK 下立即得到 EBUSY。
        // 打开后清掉该标志，保持 SG_IO 的同步语义。
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(path)?;

        let fd = OwnedFd::from(file);
        let flags = nix::fcntl::fcntl(fd.as_raw_fd(), nix::fcntl::FcntlArg::F_GETFL)?;
        let flags = nix::fcntl::OFlag::from_bits_truncate(flags) & !nix::fcntl::OFlag::O_NONBLOCK;
        nix::fcntl::fcntl(fd.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(flags))?;
        debug!("打开 SCSI 设备: {}", path);

        // direct I/O 的错误返回必须能查询尚未完成的命令，先核实当前 fd 支持 sg v3。
        pending_io(fd.as_raw_fd())?;
        Ok(Self::with_fd(fd, path))
    }

    pub(super) fn open_capture_readonly(path: &str) -> Result<ReadOnlyCapture> {
        use nix::libc;
        use nix::sys::stat::{SFlag, fstat, major};
        use std::os::unix::fs::OpenOptionsExt;
        let fd = OwnedFd::from(
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(path)?,
        );
        let stat = fstat(fd.as_raw_fd())?;
        if SFlag::from_bits_truncate(stat.st_mode) != SFlag::S_IFCHR || major(stat.st_rdev) != 21 {
            return Err(TapeError::Refused {
                reason: format!("{path} 打开的句柄不是 SCSI generic 字符设备"),
            });
        }
        let flags = nix::fcntl::fcntl(fd.as_raw_fd(), nix::fcntl::FcntlArg::F_GETFL)?;
        let flags = nix::fcntl::OFlag::from_bits_truncate(flags) & !nix::fcntl::OFlag::O_NONBLOCK;
        nix::fcntl::fcntl(fd.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(flags))?;
        if pending_io(fd.as_raw_fd())? {
            return Err(TapeError::Refused {
                reason: format!("{path} 的新只读句柄存在未完成的 SG 请求"),
            });
        }
        Ok(ReadOnlyCapture(Self::with_fd(fd, path)))
    }

    fn with_fd(fd: OwnedFd, path: &str) -> Self {
        Self {
            opened_fc_target: None,
            opened_non_fc: false,
            fd,
            path: path.to_string(),
            direct: std::array::from_fn(|_| AtomicU64::new(0)),
            mixed: std::array::from_fn(|_| AtomicU64::new(0)),
            indirect: std::array::from_fn(|_| AtomicU64::new(0)),
            command: Mutex::new(0),
            failed: AtomicBool::new(false),
            session_epoch: AtomicU64::new(0),
        }
    }

    /// 获取设备路径
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Prepare the local SG buffer before write admission and positioning.
    /// This ioctl allocates host memory and never issues a tape CDB.
    #[cfg(feature = "fdb")]
    pub(crate) fn prepare_write_buffer(&self, bytes: usize) {
        let mut attempted = self.command.lock().unwrap_or_else(|e| e.into_inner());
        let requested = bytes.min(MAX_WRITE_RESERVE_BYTES);
        if !self.failed.load(Ordering::Relaxed) && requested > *attempted {
            configure_reserved_buffer(&self.fd, &self.path, requested);
            *attempted = requested;
        }
    }

    pub(crate) fn session_epoch_value(&self) -> u64 {
        self.session_epoch.load(Ordering::Relaxed)
    }

    pub fn direct_io_stats(&self) -> DirectIoStats {
        let counts = |i: usize| IoCounts {
            direct: self.direct[i].load(Ordering::Relaxed),
            mixed: self.mixed[i].load(Ordering::Relaxed),
            indirect: self.indirect[i].load(Ordering::Relaxed),
        };
        DirectIoStats {
            read: counts(0),
            write: counts(1),
        }
    }

    /// 发起 ioctl 并解析结果。dxferp/dxfer_len 由调用方按方向准备好。
    /// 注意：`dxferp` 必须在 `dxfer_len` 为 0 时写成 0；否则必须是有效的缓冲区指针，
    /// 其生命周期覆盖整个调用，包括 ioctl 错误后等待在途 DMA 完成。
    fn execute_raw(
        &self,
        cdb: &[u8],
        direction: Direction,
        dxferp: u64,
        dxfer_len: usize,
        timeout_ms: u32,
    ) -> Result<ScsiResult> {
        self.execute_raw_inner(cdb, direction, dxferp, dxfer_len, timeout_ms, None)
    }

    fn execute_raw_inner(
        &self,
        cdb: &[u8],
        direction: Direction,
        dxferp: u64,
        dxfer_len: usize,
        timeout_ms: u32,
        capture: Option<&mut Option<RawCompletion>>,
    ) -> Result<ScsiResult> {
        let mut attempted = self.command.lock().unwrap_or_else(|e| e.into_inner());
        if self.failed.load(Ordering::Relaxed) {
            return Err(TapeError::Refused {
                reason: format!("{} 的 SG_IO 结果未定，需要重新打开并恢复", self.path),
            });
        }
        // IBM LTO may return 96 bytes. Keep the full SG u8 length budget so
        // sense is not truncated before it can be retained in the error.
        let mut sense_buf = [0u8; u8::MAX as usize];
        let mut hdr = SgIoHdr::new();

        let (cmd_len, dxfer_len) = checked_lengths(cdb.len(), dxfer_len)?;
        // Read-only diagnostics never change SG settings. A pre-sized managed
        // WRITE must not shrink its reservation on a later small transfer.
        if capture.is_none() && !matches!(direction, Direction::None) {
            prepare_transfer_buffer(&mut attempted, dxfer_len as usize, |bytes| {
                configure_reserved_buffer(&self.fd, &self.path, bytes);
            });
        }
        hdr.cmd_len = cmd_len;
        hdr.cmdp = cdb.as_ptr() as u64;
        hdr.mx_sb_len = sense_buf.len() as u8;
        hdr.sbp = sense_buf.as_mut_ptr() as u64;
        hdr.timeout = timeout_ms;
        hdr.dxfer_direction = match direction {
            Direction::None => SG_DXFER_NONE,
            Direction::FromDevice => SG_DXFER_FROM_DEV,
            Direction::ToDevice => SG_DXFER_TO_DEV,
        };
        hdr.dxfer_len = dxfer_len;
        hdr.dxferp = if dxfer_len == 0 { 0 } else { dxferp };
        // 只对磁带数据 READ/WRITE 请求 direct I/O；是否采用由内核决定，映射错误不重发。
        hdr.flags = transfer_flags(cdb, direction, dxfer_len);

        // 执行 SG_IO ioctl
        // SG_IO 可在 EINTR/设备脱离时早于命令完成返回。此时仍保持调用方缓冲区借用，
        // 只查询请求表直到设备完成，绝不再次提交 CDB；之后冻结本句柄并报告原始错误。
        let started = std::time::Instant::now();
        let result = unsafe { crate::scsi::sg_io::sg_io(self.fd.as_raw_fd(), &mut hdr) };
        let wall_us = started.elapsed().as_micros();
        if result.is_err()
            || hdr.status != 0
            || hdr.host_status != 0
            || hdr.driver_status != 0
            || crate::scsi::transport::changes_session(cdb)
        {
            self.session_epoch.fetch_add(1, Ordering::Relaxed);
        }
        if let Err(error) = result {
            self.failed.store(true, Ordering::Relaxed);
            wait_for_io_completion(
                || pending_io(self.fd.as_raw_fd()),
                || std::thread::sleep(std::time::Duration::from_millis(10)),
            );
            debug!(
                "SG_IO 失败: device={} cdb={:02x?} wall_us={} error={}",
                self.path, cdb, wall_us, error
            );
            return Err(error.into());
        }

        if let Some(capture) = capture {
            *capture = Some(RawCompletion::from_header(&hdr, &sense_buf, dxfer_len));
        }

        debug!(
            "SG_IO: device={} cdb={:02x?} bytes={} wall_us={} duration_ms={} result={:?} status={:#x} host={:#x} driver={:#x} resid={} info={:#x} sense={:02x?}",
            self.path,
            cdb,
            dxfer_len,
            wall_us,
            hdr.duration,
            result,
            hdr.status,
            hdr.host_status,
            hdr.driver_status,
            hdr.resid,
            hdr.info,
            &sense_buf[..usize::from(hdr.sb_len_wr).min(sense_buf.len())]
        );
        if hdr.flags & SG_FLAG_DIRECT_IO != 0 {
            let i = usize::from(matches!(direction, Direction::ToDevice));
            let counter = match hdr.info & SG_INFO_DIRECT_IO_MASK {
                SG_INFO_DIRECT_IO => &self.direct[i],
                SG_INFO_MIXED_IO => &self.mixed[i],
                _ => &self.indirect[i],
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        if hdr.host_status != 0 {
            warn!(
                "SG_IO 主机错误 device={} opcode={:#04x} bytes={} timeout_ms={} wall_us={} duration_ms={} status={:#x} host={:#x} driver={:#x} resid={}",
                self.path,
                cdb[0],
                dxfer_len,
                timeout_ms,
                wall_us,
                hdr.duration,
                hdr.status,
                hdr.host_status,
                hdr.driver_status,
                hdr.resid
            );
        }
        decode_completion(cdb, &hdr, &sense_buf, &self.path)
    }

    /// 执行 SCSI 命令（兼容旧接口，保留可变缓冲区签名）
    pub fn execute(
        &self,
        cdb: &[u8],
        direction: Direction,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> Result<ScsiResult> {
        let (dxferp, dxfer_len) = match direction {
            Direction::None => (0u64, 0usize),
            Direction::FromDevice => (buf.as_mut_ptr() as u64, buf.len()),
            Direction::ToDevice => (buf.as_ptr() as u64, buf.len()),
        };
        self.execute_raw(cdb, direction, dxferp, dxfer_len, timeout_ms)
    }

    /// 执行无数据传输的命令
    pub fn execute_no_data(&self, cdb: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        self.execute_raw(cdb, Direction::None, 0, 0, timeout_ms)
    }

    /// 执行读取命令
    pub fn execute_read(&self, cdb: &[u8], buf: &mut [u8], timeout_ms: u32) -> Result<ScsiResult> {
        let dxferp = buf.as_mut_ptr() as u64;
        let dxfer_len = buf.len();
        self.execute_raw(cdb, Direction::FromDevice, dxferp, dxfer_len, timeout_ms)
    }

    /// 执行写入命令。接受只读切片，避免调用方为了满足签名额外分配。
    pub fn execute_write(&self, cdb: &[u8], buf: &[u8], timeout_ms: u32) -> Result<ScsiResult> {
        let dxferp = buf.as_ptr() as u64;
        let dxfer_len = buf.len();
        self.execute_raw(cdb, Direction::ToDevice, dxferp, dxfer_len, timeout_ms)
    }
}

/// Interpret the actual SG header before any upper layer loses its residual or sense.
pub(crate) fn decode_completion(
    cdb: &[u8],
    hdr: &SgIoHdr,
    sense_buf: &[u8],
    device: &str,
) -> Result<ScsiResult> {
    if hdr.sb_len_wr as usize > sense_buf.len() {
        return Err(TapeError::InvalidResponse {
            expected: sense_buf.len(),
            actual: hdr.sb_len_wr as usize,
        });
    }
    // 检查 host/driver 错误。driver_status 低 4 位的 0x08 (DRIVER_SENSE)
    // 只是表示"sense buffer 有效"，配合 CHECK CONDITION 一起来，不是错误。
    if hdr.host_status != 0 {
        return Err(TapeError::ScsiHost(hdr.host_status));
    }
    let driver_suggest = hdr.driver_status & 0xF0;
    let driver_code = hdr.driver_status & 0x0F;
    if driver_code != 0 && driver_code != 0x08 {
        return Err(TapeError::ScsiDriver(hdr.driver_status));
    }
    if driver_suggest != 0 && driver_suggest != 0x80 {
        // 0x80 = SUGGEST_SENSE，也无需当错误
        return Err(TapeError::ScsiDriver(hdr.driver_status));
    }

    let sense = SenseInfo::from_sg(&sense_buf[..hdr.sb_len_wr as usize], hdr);
    let transferred = match transferred_bytes(cdb, hdr.status, hdr.dxfer_len, hdr.resid) {
        Ok(transferred) => transferred,
        Err(_) if invalid_write_residual(cdb, hdr.dxfer_len, hdr.resid) => {
            return Err(TapeError::ScsiWriteResidual {
                status: hdr.status,
                requested: hdr.dxfer_len,
                residual: hdr.resid,
                sense: Box::new(sense),
            });
        }
        Err(error) => return Err(error),
    };

    debug!(
        "SCSI 命令完成: cdb={:02x?}, status={:#04x}, transferred={}, duration={}ms, info={:#x}, sense={}",
        cdb, hdr.status, transferred, hdr.duration, hdr.info, sense
    );

    finish_command(hdr.status, sense, transferred, hdr.duration, device)
}

fn pending_io(fd: std::os::fd::RawFd) -> nix::Result<bool> {
    use crate::scsi::sg_io::{SG_MAX_QUEUE, SgRequestInfo, sg_get_request_table};
    let mut requests = [SgRequestInfo::default(); SG_MAX_QUEUE];
    // 数组长度、布局与 Linux SG_MAX_QUEUE/sg_req_info_t 一致；整个 ioctl 期间有效。
    unsafe {
        sg_get_request_table(fd, &mut requests)?;
    }
    Ok(requests.iter().any(|r| r.req_state == 1))
}

fn wait_for_io_completion(mut pending: impl FnMut() -> nix::Result<bool>, mut wait: impl FnMut()) {
    loop {
        match pending() {
            Ok(false) => return,
            Ok(true) | Err(nix::errno::Errno::EINTR | nix::errno::Errno::ENOMEM) => wait(),
            Err(e) => {
                // open 时已核实该 ioctl。无法再证明 DMA 完成时不能归还可能仍被设备使用的
                // 用户内存；panic 会展开并释放缓冲区，因此只能终止进程，留给上层恢复。
                log::error!("无法确认 SG_IO 已完成，拒绝释放仍可能被 DMA 使用的缓冲区: {e}");
                std::process::abort();
            }
        }
    }
}

fn invalid_write_residual(cdb: &[u8], length: u32, resid: i32) -> bool {
    use crate::scsi::cdb::opcode::{WRITE_6, WRITE_ATTRIBUTE, WRITE_FILEMARKS_6};
    matches!(
        cdb.first().copied(),
        Some(WRITE_6 | WRITE_ATTRIBUTE | WRITE_FILEMARKS_6)
    ) && (resid < 0 || resid as u32 > length)
}

fn transferred_bytes(cdb: &[u8], status: u8, length: u32, resid: i32) -> Result<usize> {
    use crate::scsi::cdb::opcode::{
        INQUIRY, MODE_SENSE_10, PERSISTENT_RESERVE_IN, PERSISTENT_RESERVE_OUT, READ_ELEMENT_STATUS,
    };
    // Writes must never normalize invalid residuals, regardless of status.
    // The SG caller retains the original residual and sense in its typed error.
    if invalid_write_residual(cdb, length, resid) {
        return Err(TapeError::NotReady(format!(
            "写入命令残差异常，resid={resid}，分配长度={length}"
        )));
    }
    // 预留和机械手盘点证据不能掩盖异常残差。非 GOOD 仍保留原始状态和 sense。
    if status == SCSI_STATUS_GOOD
        && (matches!(
            cdb.first(),
            Some(
                &INQUIRY | &PERSISTENT_RESERVE_OUT | &PERSISTENT_RESERVE_IN | &READ_ELEMENT_STATUS
            )
        ) || matches!(cdb, [MODE_SENSE_10, _, page, ..] if page & 0x3f == 0x1d))
        && (resid < 0 || resid as u32 > length)
    {
        return Err(TapeError::NotReady(format!(
            "SCSI 命令 {:#04x} 残差异常，resid={resid}，分配长度={length}",
            cdb[0]
        )));
    }
    Ok(length.saturating_sub(resid.max(0) as u32) as usize)
}

fn checked_lengths(cdb_len: usize, data_len: usize) -> Result<(u8, u32)> {
    if cdb_len == 0 || cdb_len > u8::MAX as usize || data_len > u32::MAX as usize {
        return Err(TapeError::Refused {
            reason: format!("SG_IO 长度非法: CDB={cdb_len}, data={data_len}"),
        });
    }
    Ok((cdb_len as u8, data_len as u32))
}

fn transfer_flags(cdb: &[u8], direction: Direction, len: u32) -> u32 {
    if len != 0
        && matches!(
            (cdb.first(), direction),
            (Some(0x08), Direction::FromDevice) | (Some(0x0a), Direction::ToDevice)
        )
    {
        SG_FLAG_DIRECT_IO
    } else {
        0
    }
}

impl std::fmt::Display for ScsiDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ScsiDevice({})", self.path)
    }
}

/// 把一次命令的 SCSI 状态、sense 与传输结果归类为 `Result`。
///
/// status != GOOD 要分门别类报错，而不是当成功返回 — 否则像 0x18
/// (RESERVATION CONFLICT)、0x08 (BUSY) 这类不带 sense 的状态会被吞掉，
/// 上层会以为命令成功执行（实际上 target 根本没动）。
pub(crate) fn finish_command(
    status: u8,
    sense: SenseInfo,
    transferred: usize,
    duration_ms: u32,
    device: &str,
) -> Result<ScsiResult> {
    match status {
        SCSI_STATUS_GOOD => {}
        SCSI_STATUS_CHECK_CONDITION if !sense.is_ok() => {
            return Err(TapeError::ScsiCommand {
                status,
                sense_key: sense.sense_key,
                asc: sense.asc,
                ascq: sense.ascq,
                sense: Some(Box::new(sense)),
            });
        }
        SCSI_STATUS_CHECK_CONDITION => {
            // sense 显示 NO SENSE（filemark / BOP / ILI 等提示），仍按成功对待但保留 status。
        }
        SCSI_STATUS_RESERVATION_CONFLICT => {
            return Err(TapeError::ReservationConflict {
                device: device.to_string(),
            });
        }
        SCSI_STATUS_BUSY => {
            return Err(TapeError::Busy {
                device: device.to_string(),
            });
        }
        SCSI_STATUS_TASK_SET_FULL => {
            return Err(TapeError::ScsiStatus {
                device: device.to_string(),
                status,
            });
        }
        _ => {
            return Err(TapeError::ScsiStatus {
                device: device.to_string(),
                status,
            });
        }
    }

    Ok(ScsiResult {
        status,
        sense,
        transferred,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_probes_do_not_grow_the_sg_buffer_and_bulk_io_grows_it_once() {
        let mut attempted = 0;
        let mut requests = Vec::new();
        for bytes in [0, 96, 252, 4096, SMALL_TRANSFER_BYTES] {
            prepare_transfer_buffer(&mut attempted, bytes, |size| requests.push(size));
        }
        assert!(requests.is_empty());
        for bytes in [524288, 524288, 8 << 20] {
            prepare_transfer_buffer(&mut attempted, bytes, |size| requests.push(size));
        }
        assert_eq!(requests, [INITIAL_RESERVE_BYTES]);
        let mut prepared = 8 << 20;
        prepare_transfer_buffer(&mut prepared, 524288, |_| panic!("预留不得缩小"));
        assert_eq!(prepared, 8 << 20);
    }

    #[test]
    fn write_residual_cannot_be_normalized_into_success() {
        for command in [
            crate::scsi::cdb::opcode::WRITE_6,
            crate::scsi::cdb::opcode::WRITE_ATTRIBUTE,
        ] {
            for residual in [-1, 17] {
                assert!(transferred_bytes(&[command], 0, 16, residual).is_err());
            }
            assert_eq!(transferred_bytes(&[command], 0, 16, 3).unwrap(), 13);
        }
    }

    #[test]
    fn identity_and_reservation_reject_invalid_residual() {
        for (opcode, len) in [(0x12, 96), (0x5f, 24)] {
            assert!(transferred_bytes(&[opcode], 0, len, -1).is_err());
            assert!(transferred_bytes(&[opcode], 0, len, len as i32 + 1).is_err());
            assert_eq!(
                transferred_bytes(&[opcode], 0, len, 1).unwrap(),
                (len - 1) as usize
            );
        }
    }
    #[test]
    fn status_reads_check_signed_residual_only_on_good_completions() {
        let cdb = crate::scsi::cdb::persistent_reserve_in(0, 1024);
        assert!(transferred_bytes(&cdb, 0, 1024, -1).is_err());
        assert!(transferred_bytes(&cdb, 0, 1024, 1025).is_err());
        assert_eq!(transferred_bytes(&cdb, 0, 1024, 1016).unwrap(), 8);
        assert_eq!(transferred_bytes(&cdb, 2, 1024, -1).unwrap(), 1024);
        assert!(transferred_bytes(&[0xb8], 0, 1024, -1).is_err());
        assert!(transferred_bytes(&[0x5a, 0, 0x1d], 0, 255, 256).is_err());
        assert_eq!(transferred_bytes(&[0x08], 0, 1024, -1).unwrap(), 1024);
    }

    #[test]
    fn raw_capture_keeps_unmapped_status_and_signed_residual() {
        let hdr = SgIoHdr {
            status: 2,
            masked_status: 1,
            msg_status: 3,
            host_status: 7,
            driver_status: 8,
            info: 1,
            duration: 32,
            sb_len_wr: 3,
            resid: -9,
            ..Default::default()
        };
        let completion = RawCompletion::from_header(&hdr, &[0x72, 6, 0x29, 0xff], 4096);
        assert_eq!(completion.status, 2);
        assert_eq!(completion.masked_status, 1);
        assert_eq!(completion.msg_status, 3);
        assert_eq!(completion.host_status, 7);
        assert_eq!(completion.driver_status, 8);
        assert_eq!(completion.info, 1);
        assert_eq!(completion.duration_ms, 32);
        assert_eq!(completion.sb_len_wr, 3);
        assert_eq!(completion.sense_bytes, [0x72, 6, 0x29]);
        assert_eq!(completion.resid, -9);
        assert_eq!(completion.requested_len, 4096);
    }

    #[test]
    fn sg_check_condition_retains_reported_transfer_on_command_error() {
        let hdr = SgIoHdr {
            status: 2,
            driver_status: 8,
            dxfer_len: 512,
            resid: 128,
            sb_len_wr: 8,
            duration: 7,
            ..Default::default()
        };
        let raw = [0x72, 3, 0x0c, 0, 0, 0, 0, 0];
        let error = decode_completion(&[0x0a], &hdr, &raw, "test:drive").unwrap_err();
        let TapeError::ScsiCommand { status: 2, .. } = error else {
            panic!("expected CHECK CONDITION error: {error:?}");
        };
        let sense = error.sense_info().unwrap();
        assert_eq!(sense.raw_bytes(), raw);
        let completion = sense.sg_completion().unwrap();
        assert_eq!(completion.resid(), 128);
        assert_eq!(completion.requested_len(), 512);
        assert_eq!(completion.reported_transferred(), Some(384));
    }

    #[test]
    fn sg_completion_preserves_invalid_write_residual_and_does_not_certify_host_error() {
        let raw = [0x72, 0, 0, 0, 0, 0, 0, 0];
        let mut hdr = SgIoHdr {
            status: 2,
            driver_status: 8,
            dxfer_len: 512,
            resid: -1,
            sb_len_wr: 8,
            ..Default::default()
        };
        for residual in [-1, 513] {
            hdr.resid = residual;
            let error = decode_completion(&[0x0a], &hdr, &raw, "test:drive").unwrap_err();
            assert!(
                matches!(error, TapeError::ScsiWriteResidual { residual: value, .. } if value == residual)
            );
            let completion = error.sense_info().unwrap().sg_completion().unwrap();
            assert_eq!(completion.resid(), residual);
            assert_eq!(completion.reported_transferred(), None);
        }
        hdr.resid = 0;
        let reply = decode_completion(&[0x0a], &hdr, &raw, "test:drive").unwrap();
        let error = reply.into_good().unwrap_err();
        assert_eq!(
            error
                .sense_info()
                .unwrap()
                .sg_completion()
                .unwrap()
                .reported_transferred(),
            Some(512)
        );
        hdr.host_status = 3;
        assert!(matches!(
            decode_completion(&[0x0a], &hdr, &raw, "test:drive"),
            Err(TapeError::ScsiHost(3))
        ));
        hdr.host_status = 0;
        hdr.driver_status = 4;
        assert!(matches!(
            decode_completion(&[0x0a], &hdr, &raw, "test:drive"),
            Err(TapeError::ScsiDriver(4))
        ));
    }

    #[test]
    fn command_error_preserves_current_versus_deferred_diagnostics() {
        let error = |response| {
            let mut raw = [0u8; 18];
            raw[0] = response;
            raw[2] = 3;
            raw[7] = 10;
            raw[12] = 0x11;
            finish_command(2, SenseInfo::from_bytes(&raw), 0, 1, "test:drive").unwrap_err()
        };
        let current = error(0x70);
        let deferred = error(0x71);
        assert_ne!(current.to_string(), deferred.to_string());
        let original = current.sense_info().unwrap().raw_bytes().to_vec();
        assert_eq!(original.len(), 18);
        assert_eq!(original[0], 0x70);
        assert_eq!(
            current.sense_info().unwrap().current_condition(),
            Some((3, 0x11, 0))
        );
        assert!(deferred.sense_info().unwrap().current_condition().is_none());
        let wrapped = TapeError::CommitFailed {
            stage: "写索引".into(),
            source: Box::new(current),
        };
        assert_eq!(wrapped.sense_info().unwrap().raw_bytes(), original);
    }

    #[test]
    fn interrupted_io_waits_for_completion_without_resubmitting() {
        let mut states = [Ok(true), Err(nix::errno::Errno::EINTR), Ok(true), Ok(false)].into_iter();
        let mut waits = 0;
        wait_for_io_completion(|| states.next().unwrap(), || waits += 1);
        assert_eq!(waits, 3);
        assert!(states.next().is_none());
    }

    #[test]
    fn sg_request_table_matches_linux_64_bit_layout() {
        use crate::scsi::sg_io::SgRequestInfo;
        assert_eq!(std::mem::size_of::<SgRequestInfo>(), 24);
        assert_eq!(std::mem::offset_of!(SgRequestInfo, usr_ptr), 8);
        assert_eq!(std::mem::offset_of!(SgRequestInfo, duration), 16);
    }

    #[test]
    fn direct_io_only_for_nonempty_tape_data_in_matching_direction() {
        assert_eq!(
            transfer_flags(&[0x08], Direction::FromDevice, 524288),
            SG_FLAG_DIRECT_IO
        );
        assert_eq!(
            transfer_flags(&[0x0a], Direction::ToDevice, 1),
            SG_FLAG_DIRECT_IO
        );
        for (cdb, dir, len) in [
            (0x08, Direction::ToDevice, 512),
            (0x0a, Direction::FromDevice, 512),
            (0x0a, Direction::ToDevice, 0),
            (0x8d, Direction::ToDevice, 512),
            (0x12, Direction::FromDevice, 512),
            (0x10, Direction::None, 0),
        ] {
            assert_eq!(transfer_flags(&[cdb], dir, len), 0);
        }
    }

    #[test]
    fn reject_sg_lengths_before_truncating() {
        assert!(checked_lengths(0, 0).is_err());
        assert!(checked_lengths(256, 0).is_err());
        assert!(checked_lengths(6, u32::MAX as usize + 1).is_err());
        assert_eq!(checked_lengths(16, 0).unwrap(), (16, 0));
    }
}
