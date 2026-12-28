//! Independent Linux LTO-8 benchmark. Shares only the kernel ABI definitions.
#[allow(dead_code)]
#[path = "../../src/scsi/sg_io.rs"]
mod sg_io;
use nix::libc;
use serde_json::{Value, json};
use sg_io::*;
use std::cell::{Cell, RefCell};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::time::{Duration, Instant};

const MIB: usize = 1 << 20;
const RECORD: usize = MIB / 2;
const BATCH: usize = 8 * MIB;
fn size_bytes(value: &str) -> Option<usize> {
    match value {
        "256" => Some(256 * MIB),
        "2048" => Some(2048 * MIB),
        _ => None,
    }
}

struct Probe {
    fd: RawFd,
    trace: Option<RefCell<File>>,
    started: Instant,
    initial_pr_in: Cell<bool>,
}

impl Probe {
    fn try_record(&self, event: Value) -> std::io::Result<()> {
        if let Some(trace) = &self.trace {
            let mut trace = trace.borrow_mut();
            let mut line = serde_json::to_vec(&event).map_err(std::io::Error::other)?;
            line.push(b'\n');
            trace.write_all(&line)?;
        }
        Ok(())
    }

    fn record(&self, event: Value) {
        self.try_record(event).expect("记录证据失败，停止发令");
    }

    // INQUIRY does not consume the initial medium-change notification. Only
    // the first following READ KEYS may retry, once, before any PR OUT.
    fn take_initial_pr_in_retry(&self, cdb: &[u8], direction: i32) -> bool {
        cdb[0] != 0x12
            && self.initial_pr_in.replace(false)
            && cdb == [0x5e, 0, 0, 0, 0, 0, 0, 4, 0, 0]
            && direction == SG_DXFER_FROM_DEV
    }
}

fn plan(size: usize) -> Value {
    json!({"bytes": size, "batch_bytes": BATCH, "record_bytes": RECORD,
        "write_commands": size / BATCH, "body_barrier_commands": 1, "body_barrier_filemarks": 0, "filemark_count": 1,
        "eod_advance": size / RECORD + 1})
}

fn raw_completion(io: &SgIoHdr, sense: &[u8]) -> Value {
    json!({"status": io.status, "masked_status": io.masked_status,
        "msg_status": io.msg_status, "host_status": io.host_status,
        "driver_status": io.driver_status, "residual": io.resid,
        "info": io.info, "duration_ms": io.duration, "sb_len_wr": io.sb_len_wr,
        "sense": &sense[..sense.len().min(io.sb_len_wr as usize)]})
}

fn initial_medium_change(io: &SgIoHdr, sense: &[u8]) -> bool {
    if io.status != SCSI_STATUS_CHECK_CONDITION
        || io.host_status != 0
        || io.driver_status != 8 // DRIVER_SENSE: ioctl completed with autosense.
        || io.msg_status != 0
        || io.resid < 0
        || io.resid as u32 != io.dxfer_len
    {
        return false;
    }
    let Some(sense) = sense.get(..io.sb_len_wr as usize) else {
        return false;
    };
    if sense.len() < 8 || sense.len() < 8 + sense[7] as usize {
        return false;
    }
    match sense[0] & 0x7f {
        // Current fixed or descriptor sense only (deferred error is unsafe).
        0x70 => sense.len() >= 14 && sense[7] >= 6 && sense[2] == 6 && sense[12..14] == [0x28, 0],
        0x72 => sense[1..4] == [6, 0x28, 0],
        _ => false,
    }
}

fn send(
    probe: &Probe,
    cdb: &[u8],
    direction: i32,
    buf: &mut [u8],
    timeout: u32,
    exact: bool,
) -> (usize, Instant, Instant) {
    send_with(probe, cdb, direction, buf, timeout, exact, |io, sense| {
        io.sbp = sense.as_mut_ptr() as u64;
        // SAFETY: synchronous SG_IO with signals blocked and live buffers throughout.
        unsafe { sg_io(probe.fd, io) }
    })
}

fn send_with(
    probe: &Probe,
    cdb: &[u8],
    direction: i32,
    buf: &mut [u8],
    timeout: u32,
    exact: bool,
    mut issue: impl FnMut(&mut SgIoHdr, &mut [u8]) -> nix::Result<libc::c_int>,
) -> (usize, Instant, Instant) {
    let mut retry_initial_ua = probe.take_initial_pr_in_retry(cdb, direction);
    loop {
        let mut sense = [0u8; u8::MAX as usize];
        let mut io = SgIoHdr {
            dxfer_direction: direction,
            cmd_len: cdb.len() as u8,
            mx_sb_len: sense.len() as u8,
            dxfer_len: buf.len() as u32,
            dxferp: if buf.is_empty() {
                0
            } else {
                buf.as_mut_ptr() as u64
            },
            cmdp: cdb.as_ptr() as u64,
            timeout,
            ..Default::default()
        };
        let start = Instant::now();
        let result = issue(&mut io, &mut sense);
        let end = Instant::now();
        if let Err(error) = result {
            // Record failure even if the request table cannot subsequently be
            // read. Do not inspect ioctl output or release any DMA buffer
            // before the outstanding request has been drained.
            let recorded = if probe.trace.is_some() {
                probe.try_record(json!({"event": "sg_completion", "cdb": cdb, "direction": direction,
                    "requested_bytes": buf.len(), "start_ns": start.duration_since(probe.started).as_nanos() as u64,
                    "end_ns": end.duration_since(probe.started).as_nanos() as u64,
                    "ioctl_error": error as i32, "completion": null, "response": null}))
            } else {
                Ok(())
            };
            let _ = writeln!(
                std::io::stderr(),
                "命令结果未确认，保留原预留，禁止重放。CDB={cdb:02x?} ioctl={error}"
            );
            if let Err(error) = &recorded {
                let _ = writeln!(std::io::stderr(), "SG 失败证据写入失败: {error}");
            }
            wait_pending(probe.fd);
            std::process::exit(1);
        }
        if probe.trace.is_some() {
            let response = if direction == SG_DXFER_FROM_DEV
                && cdb[0] != 0x08
                && io.resid >= 0
                && io.resid as usize <= buf.len()
            {
                Some(&buf[..buf.len() - io.resid as usize])
            } else {
                None
            };
            probe.record(json!({"event": "sg_completion", "cdb": cdb, "direction": direction,
                "requested_bytes": buf.len(), "start_ns": start.duration_since(probe.started).as_nanos() as u64,
                "end_ns": end.duration_since(probe.started).as_nanos() as u64,
                "ioctl_error": null, "completion": raw_completion(&io, &sense), "response": response}));
        }
        if retry_initial_ua && initial_medium_change(&io, &sense) {
            retry_initial_ua = false;
            eprintln!(
                "初次 PR IN 收到介质变化 Unit Attention 06/28/00，原响应={:02x?}，只重查一次注册键",
                &sense[..io.sb_len_wr as usize]
            );
            continue;
        }
        if io.status != 0
            || io.host_status != 0
            || io.driver_status != 0
            || io.info & 1 != 0
            || io.sb_len_wr as usize > sense.len()
            || io.resid < 0
            || io.resid as usize > buf.len()
            || (exact && (io.resid != 0 || io.sb_len_wr != 0))
            || (cdb[0] == 0x0a && (io.sb_len_wr != 0 || io.info & SG_INFO_DIRECT_IO_MASK != 0))
        {
            eprintln!(
                "命令未确认，保留原预留，禁止重放。CDB={cdb:02x?} rc={result:?} status={} host={} driver={} resid={} sense={:02x?}",
                io.status,
                io.host_status,
                io.driver_status,
                io.resid,
                &sense[..sense.len().min(io.sb_len_wr as usize)]
            );
            std::process::exit(1)
        }
        return (buf.len() - io.resid as usize, start, end);
    }
}
fn pending(fd: RawFd) -> nix::Result<bool> {
    let mut requests = [SgRequestInfo::default(); SG_MAX_QUEUE];
    // SAFETY: SG v3 request table is fixed-size; storage lives through ioctl.
    unsafe {
        sg_get_request_table(fd, &mut requests)?;
    }
    Ok(requests.iter().any(|request| request.req_state == 1))
}

fn wait_pending(fd: RawFd) {
    loop {
        match pending(fd) {
            Ok(false) => return,
            Ok(true) | Err(nix::errno::Errno::EINTR | nix::errno::Errno::ENOMEM) => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(error) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "无法核实 SG 请求完成状态，进程停止并保留原预留: {error}"
                );
                std::process::abort();
            }
        }
    }
}

fn read(fd: &Probe, cdb: &[u8], buf: &mut [u8]) -> usize {
    send(fd, cdb, SG_DXFER_FROM_DEV, buf, 30000, false).0
}
fn matches_id(data: &[u8], id: &str) -> bool {
    !id.is_empty()
        && data.starts_with(id.as_bytes())
        && data[id.len()..].iter().all(|&x| x == 0 || x == 32)
}
fn drive(fd: &Probe, id: &str) {
    let mut b = [0; 252];
    let n = read(fd, &[0x12, 0, 0, 0, 96, 0], &mut b[..96]);
    assert!(
        n >= 36
            && b[0] & 31 == 1
            && matches_id(&b[8..16], "IBM")
            && matches_id(&b[16..32], "ULT3580-TD8"),
        "驱动器型号不符"
    );
    let n = read(fd, &[0x12, 1, 0x80, 0, 252, 0], &mut b);
    assert!(n >= 4, "驱动器序列号响应不完整");
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    assert!(
        n >= 4 + len && b[1] == 0x80 && matches_id(&b[4..4 + len], id),
        "驱动器序列号不符"
    );
}
fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(b[i..i + 4].try_into().unwrap())
}
fn vcr(fd: &Probe) {
    let mut b = [0; 512];
    // Driver-maintained VCR. Keep the raw attribute response as evidence;
    // equality across WRITE/WFM is not a continuity proof.
    let n = read(
        fd,
        &[0x8c, 0, 0, 0, 0, 0, 0, 1, 0, 9, 0, 0, 2, 0, 0, 0],
        &mut b,
    );
    assert!(n >= 9, "VCR 响应头不完整");
    let len = u16::from_be_bytes([b[7], b[8]]) as usize;
    assert!(
        len > 0
            && n >= 9 + len
            && u32_at(&b, 0) >= 5 + len as u32
            && b[4..6] == [0, 9]
            && b[6] & 3 == 0,
        "VCR 属性响应不完整"
    );
}

fn medium(fd: &Probe, id: &str) {
    let mut b = [0; 512];
    let n = read(
        fd,
        &[0x8c, 0, 0, 0, 0, 0, 0, 0, 4, 1, 0, 0, 2, 0, 0, 0],
        &mut b,
    );
    assert!(n >= 9, "MAM 介质序列号响应不完整");
    let len = u16::from_be_bytes([b[7], b[8]]) as usize;
    assert!(
        n >= 9 + len
            && u32_at(&b, 0) >= 5 + len as u32
            && b[4..6] == [4, 1]
            && b[6] & 3 == 1
            && matches_id(&b[9..9 + len], id),
        "MAM 介质序列号不符"
    );
}
fn check_pr(fd: &Probe, key: u64) -> u32 {
    let mut generation = None;
    for action in [0, 1] {
        let mut b = [0; 1024];
        let n = read(fd, &[0x5e, action, 0, 0, 0, 0, 0, 4, 0, 0], &mut b);
        let len = if key == 0 {
            0
        } else if action == 0 {
            8
        } else {
            16
        };
        assert!(
            n >= 8 + len
                && u32_at(&b, 4) == len as u32
                && (key == 0 || (b[8..16] == key.to_be_bytes() && (action == 0 || b[21] == 3))),
            "PR 状态不符"
        );
        assert_eq!(
            *generation.get_or_insert(u32_at(&b, 0)),
            u32_at(&b, 0),
            "PR 代次变化"
        );
    }
    generation.expect("两条 PR IN 响应均已核验")
}
fn pr(fd: &Probe, action: u8, kind: u8, key: u64, next: u64) {
    let mut b = [0; 24];
    b[..8].copy_from_slice(&key.to_be_bytes());
    b[8..16].copy_from_slice(&next.to_be_bytes());
    send(
        fd,
        &[0x5f, action, kind, 0, 0, 0, 0, 0, 24, 0],
        SG_DXFER_TO_DEV,
        &mut b,
        30000,
        true,
    );
}
fn mode(fd: &Probe) -> (u8, u32) {
    let mut b = [0; 16];
    assert_eq!(read(fd, &[0x5a, 0, 0x3f, 0, 0, 0, 0, 0, 16, 0], &mut b), 16);
    assert!(
        u16::from_be_bytes([b[0], b[1]]) >= 14
            && b[4] & 1 == 0
            && b[6..8] == [0, 8]
            && b[3] & 128 == 0,
        "块模式或写保护状态异常"
    );
    (b[3], u32_at(&b, 12) & 0xffffff)
}
fn set_mode(fd: &Probe, (header, block): (u8, u32)) {
    let mut b = [0; 16];
    b[3] = header;
    b[7] = 8;
    b[13..].copy_from_slice(&block.to_be_bytes()[1..]);
    send(
        fd,
        &[0x55, 0x10, 0, 0, 0, 0, 0, 0, 16, 0],
        SG_DXFER_TO_DEV,
        &mut b,
        30000,
        true,
    );
    assert_eq!(mode(fd), (header, block), "块模式回读失败");
}
fn position(fd: &Probe) -> u32 {
    let mut b = [0; 20];
    assert_eq!(read(fd, &[0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0], &mut b), 20);
    assert!(b[0] & 0x46 == 0 && b[1] == 1, "P1 位置不可确认");
    u32_at(&b, 4)
}
fn release(fd: &Probe, key: u64) {
    check_pr(fd, key);
    pr(fd, 2, 3, key, 0);
    pr(fd, 0, 0, key, 0);
    check_pr(fd, 0);
}
#[expect(clippy::chunks_exact_to_as_chunks, reason = "保留实测的切片迭代方式")]
fn main() {
    use nix::sys::signal::SigSet;
    let a: Vec<_> = std::env::args().collect();
    if a.len() == 2 && a[1] == "--help" {
        println!(
            "仅供已交还、已独占的 TD8 专用测试带。追加 256 MiB 裸文件和文件标记。\n检查  scsi-write-probe-rs /dev/sgN 驱动器序列号 MAM介质序列号 1 --inspect\n写入  scsi-write-probe-rs /dev/sgN 驱动器序列号 MAM介质序列号 1 EOD块号 8 --write-scratch\n用 --write-scratch-stdin 可从标准输入读取 256 MiB。\n资格验证  scsi-write-probe-rs /dev/sgN 驱动器序列号 MAM介质序列号 1 EOD块号 8 --qualify-scratch 256|2048 新证据.jsonl\n仅生成计划  scsi-write-probe-rs --plan 256|2048"
        );
        return;
    }
    if a.len() == 3 && a[1] == "--plan" {
        let size = size_bytes(&a[2]).expect("仅接受 256 或 2048 MiB");
        println!("{}", plan(size));
        return;
    }
    let qualify = a.len() == 10 && a[6] == "8" && a[7] == "--qualify-scratch";
    let inspect = a.len() == 6 && a[5] == "--inspect";
    let write = a.len() == 8
        && a[6] == "8"
        && matches!(a[7].as_str(), "--write-scratch" | "--write-scratch-stdin");
    if !(inspect || write || qualify)
        || a[4] != "1"
        || !a[1]
            .strip_prefix("/dev/sg")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|x| x.is_ascii_digit()))
        || a[2].trim().is_empty()
        || a[3].trim().is_empty()
    {
        eprintln!("请用 --help 查看参数，显式指定设备、测试介质和分区");
        std::process::exit(2)
    }
    let size = if qualify {
        size_bytes(&a[8]).expect("仅接受 256 或 2048 MiB")
    } else {
        256 * MIB
    };
    let advance = (size / RECORD) as u32 + 1;
    let expected = if inspect {
        0
    } else {
        a[5].parse::<u32>()
            .ok()
            .filter(|&n| n > 0 && n <= u32::MAX - advance)
            .expect("P1 卷尾块号无效")
    };
    let trace = qualify.then(|| {
        RefCell::new(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&a[9])
                .expect("证据文件必须尚不存在"),
        )
    });
    SigSet::all().thread_block().unwrap();
    let mut rng = File::open("/dev/urandom").unwrap();
    let mut seed = [0; 8];
    rng.read_exact(&mut seed).unwrap();
    let key = (u64::from_ne_bytes(seed) & 0x00ff_ffff_ffff_ffff) | 0x7b00_0000_0000_0000;
    let mut memory = vec![0_u8; if inspect { 0 } else { size + 4095 }];
    let body = if inspect {
        &mut memory[..]
    } else {
        let offset = memory.as_ptr().align_offset(4096);
        let body = &mut memory[offset..offset + size];
        if a[7] == "--write-scratch-stdin" {
            std::io::stdin()
                .read_exact(body)
                .expect("标准输入不足 256 MiB，未打开驱动器");
        } else {
            rng.read_exact(body).unwrap();
        }
        body
    };
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_EXCL | libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&a[1])
        .unwrap_or_else(|e| {
            eprintln!("独占打开驱动器失败: {e}");
            std::process::exit(1)
        });
    let st = file.metadata().unwrap();
    assert!(
        st.file_type().is_char_device() && libc::major(st.rdev()) == 21,
        "需要 SG 字符设备"
    );
    let fd = file.as_raw_fd();
    // SAFETY: valid fd. Clear O_NONBLOCK after the exclusive open.
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFL, 0) }, 0);
    assert!(
        !pending(fd).expect("无法检查 SG 请求表"),
        "新句柄存在在途请求"
    );
    let mut scsi_id = SgScsiId::default();
    // SAFETY: fixed-size SG_GET_SCSI_ID output structure and valid fd.
    unsafe {
        sg_get_scsi_id(fd, &mut scsi_id).expect("无法检查 SG 设备地址");
    }
    let probe = Probe {
        fd,
        trace,
        started: Instant::now(),
        initial_pr_in: Cell::new(true),
    };
    let fd = &probe;
    if qualify {
        probe.record(
            json!({"event": "qualification_start", "schema_version": 1, "device": a[1], "drive": a[2],
            "medium_serial": a[3], "partition": 1, "expected_eod": expected,
            "geometry": plan(size), "hctl": format!("{}:{}:{}:{}", scsi_id.host, scsi_id.channel,
            scsi_id.target, scsi_id.lun), "pr_key": format!("{key:#018x}")}),
        );
    }
    drive(fd, &a[2]);
    check_pr(fd, 0);
    send(fd, &[0; 6], SG_DXFER_NONE, &mut [], 30000, true);
    medium(fd, &a[3]);
    eprintln!("测试 PR key={key:#018x}。异常时保留预留，禁止重放。");
    pr(fd, 0, 0, 0, key);
    pr(fd, 1, 3, key, 0);
    let claimed_generation = check_pr(fd, key);
    medium(fd, &a[3]);
    if qualify {
        vcr(fd);
    }
    send(
        fd,
        &[0x92, 0x1a, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        SG_DXFER_NONE,
        &mut [],
        600000,
        true,
    );
    let eod = position(fd);
    let orig = mode(fd);
    if inspect || eod != expected {
        release(fd, key);
        println!(r#"{{"partition":1,"eod":{eod},"record_bytes":{}}}"#, orig.1);
        assert!(inspect, "卷尾与指定块号不同，未写入");
        return;
    }
    set_mode(fd, (orig.0, RECORD as u32));
    let mut reserved = 0;
    // SAFETY: valid int pointers, both ioctls are synchronous.
    unsafe {
        if sg_set_reserved_size(fd.fd, &(BATCH as i32)).is_err() {
            eprintln!("SG 缓冲申请失败，继续使用间接分配");
        }
        sg_get_reserved_size(fd.fd, &mut reserved).unwrap();
    }
    assert_eq!(position(fd), expected);
    let generation = check_pr(fd, key);
    if qualify {
        assert_eq!(generation, claimed_generation, "写入前 PR 代次发生变化");
        probe.record(json!({"event":"body_start", "sg_reserved_bytes": reserved, "pr_generation": generation}));
    }
    let mut first = None;
    let mut last = Instant::now();
    let mut total = Duration::ZERO;
    let mut max = Duration::ZERO;
    let write = [0x0a, 1, 0, 0, (BATCH / RECORD) as u8, 0];
    for block in body.chunks_exact_mut(BATCH) {
        let (_, start, end) = send(fd, &write, SG_DXFER_TO_DEV, block, 120000, true);
        first.get_or_insert(start);
        last = end;
        total += end - start;
        max = max.max(end - start);
    }
    let window = last - first.unwrap();
    assert!(!window.is_zero() && window >= total);
    if qualify {
        probe.record(json!({"event":"body_completed", "bytes":size,
            "command_span_ns": window.as_nanos() as u64,
            "command_sum_ns": total.as_nanos() as u64}));
        // Non-IMMED zero count does not create a filemark. Verify it leaves
        // position after all requested records, then write the normal end mark.
        send(
            fd,
            &[0x10, 0, 0, 0, 0, 0],
            SG_DXFER_NONE,
            &mut [],
            600000,
            true,
        );
        assert_eq!(position(fd), expected + advance - 1);
    }
    send(
        fd,
        &[0x10, 0, 0, 0, 1, 0],
        SG_DXFER_NONE,
        &mut [],
        600000,
        true,
    );
    let end = position(fd);
    assert_eq!(end, expected + advance);
    if qualify {
        medium(fd, &a[3]);
        vcr(fd);
        assert_eq!(check_pr(fd, key), generation, "正文期间 PR 代次发生变化");
        send(
            fd,
            &[0x92, 0x1a, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            SG_DXFER_NONE,
            &mut [],
            600000,
            true,
        );
        assert_eq!(position(fd), end, "再次定位后的实际 EOD 不符");
        let mut locate = [0u8; 16];
        locate[0] = 0x92;
        locate[1] = 2; // CP=1, DEST_TYPE=0 (logical object), IMMED=0.
        locate[3] = 1;
        locate[4..12].copy_from_slice(&u64::from(expected).to_be_bytes());
        send(fd, &locate, SG_DXFER_NONE, &mut [], 600000, true);
        assert_eq!(position(fd), expected, "读回起始位置不同");
        let mut read_buffer = vec![0; BATCH];
        let read_cdb = [0x08, 1, 0, 0, (BATCH / RECORD) as u8, 0];
        for chunk in body.chunks_exact(BATCH) {
            send(
                fd,
                &read_cdb,
                SG_DXFER_FROM_DEV,
                &mut read_buffer,
                120000,
                true,
            );
            assert!(chunk == read_buffer, "正文逐字节读回不符，禁止重放");
        }
        assert_eq!(position(fd), end - 1);
        send(
            fd,
            &[0x92, 0x1a, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            SG_DXFER_NONE,
            &mut [],
            600000,
            true,
        );
        assert_eq!(position(fd), end, "读回后 EOD 不符");
        medium(fd, &a[3]);
        vcr(fd);
        assert_eq!(check_pr(fd, key), generation, "读回期间 PR 代次发生变化");
        probe.record(json!({"event":"readback_completed", "bytes": size, "exact": true}));
    }
    set_mode(fd, orig);
    release(fd, key);
    if qualify {
        probe.record(json!({"event": "qualification_completed", "start_eod": expected,
            "end_eod": end, "bytes": size, "body_barrier_confirmed": true,
            "filemark_confirmed": true, "eod_locate_confirmed": true, "readback_confirmed": true, "pr_released": true}));
        probe
            .trace
            .as_ref()
            .unwrap()
            .borrow()
            .sync_all()
            .expect("证据文件同步失败");
    }
    let span = window.as_secs_f64();
    println!(
        r#"{{"partition":1,"start_eod":{expected},"end_eod":{end},"bytes":{size},"batch_bytes":{BATCH},"write_commands":{},"sg_reserved_bytes":{reserved},"command_span_s":{span:.9},"command_sum_s":{:.9},"between_commands_s":{:.9},"max_command_s":{:.9},"average_MB_s":{:.3},"average_MiB_s":{:.3},"filemark_confirmed":true}}"#,
        size / BATCH,
        total.as_secs_f64(),
        (window - total).as_secs_f64(),
        max.as_secs_f64(),
        size as f64 / span / 1e6,
        (size / MIB) as f64 / span
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_read_keys_retries_once_only_for_current_medium_change() {
        let probe = Probe {
            fd: -1,
            trace: None,
            started: Instant::now(),
            initial_pr_in: std::cell::Cell::new(true),
        };
        let cdb = [0x5e, 0, 0, 0, 0, 0, 0, 4, 0, 0];
        let mut buf = [0; 1024];
        let mut calls = 0;
        let (n, _, _) = send_with(
            &probe,
            &cdb,
            SG_DXFER_FROM_DEV,
            &mut buf,
            30000,
            false,
            |io, sense| {
                calls += 1;
                if calls == 1 {
                    io.status = 2;
                    io.driver_status = 8;
                    io.resid = 1024;
                    io.info = 1;
                    io.sb_len_wr = 18;
                    sense[..18].copy_from_slice(&[
                        0x70, 0, 6, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x28, 0, 0, 0, 0, 0,
                    ]);
                } else {
                    io.resid = 1016;
                }
                Ok(0)
            },
        );
        assert_eq!(n, 8);
        assert_eq!(calls, 2);
        assert!(!probe.take_initial_pr_in_retry(&cdb, SG_DXFER_FROM_DEV));
        let probe = Probe {
            initial_pr_in: std::cell::Cell::new(true),
            ..probe
        };
        assert!(
            !probe.take_initial_pr_in_retry(&[0x5f, 0, 0, 0, 0, 0, 0, 0, 24, 0], SG_DXFER_TO_DEV)
        );
        assert!(!probe.take_initial_pr_in_retry(&cdb, SG_DXFER_FROM_DEV));
    }

    #[test]
    fn deferred_truncated_and_transport_failed_sense_never_retries() {
        let mut sense = [0x70, 0, 6, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x28, 0, 0, 0, 0, 0];
        let mut io = SgIoHdr {
            status: 2,
            driver_status: 8,
            dxfer_len: 1024,
            resid: 1024,
            sb_len_wr: 18,
            ..Default::default()
        };
        assert!(initial_medium_change(&io, &sense));
        sense[0] = 0x71;
        assert!(!initial_medium_change(&io, &sense));
        sense[0] = 0x70;
        io.sb_len_wr = 13;
        assert!(!initial_medium_change(&io, &sense));
        io.sb_len_wr = 18;
        io.host_status = 1;
        assert!(!initial_medium_change(&io, &sense));
        io.host_status = 0;
        sense[12] = 0x29;
        assert!(!initial_medium_change(&io, &sense));
        sense[12] = 0x28;
        io.resid = 1016;
        assert!(!initial_medium_change(&io, &sense));
    }

    #[test]
    fn failed_ioctl_evidence_precedes_pending_table_verification() {
        const TRACE_PATH: &str = "TAPE_RS_TEST_FAILED_IOCTL_TRACE";
        if let Some(path) = std::env::var_os(TRACE_PATH) {
            // The child deliberately aborts on an unconfirmable request table.
            // SAFETY: setrlimit copies this valid RLIMIT_CORE structure.
            assert_eq!(
                unsafe {
                    libc::setrlimit(
                        libc::RLIMIT_CORE,
                        &libc::rlimit {
                            rlim_cur: 0,
                            rlim_max: 0,
                        },
                    )
                },
                0
            );
            let probe = Probe {
                fd: -1,
                trace: Some(RefCell::new(
                    OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(path)
                        .unwrap(),
                )),
                started: Instant::now(),
                initial_pr_in: Cell::new(false),
            };
            send_with(
                &probe,
                &[0x0a, 1, 0, 0, 1, 0],
                SG_DXFER_TO_DEV,
                &mut [0; 32],
                30000,
                true,
                |_, _| Err(nix::errno::Errno::EIO),
            );
            unreachable!("unconfirmed ioctl must not return");
        }
        let path = std::env::temp_dir().join(format!(
            "tape-rs-failed-ioctl-{}-{:?}.jsonl",
            std::process::id(),
            Instant::now()
        ));
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::failed_ioctl_evidence_precedes_pending_table_verification",
                "--nocapture",
            ])
            .env(TRACE_PATH, &path)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("无法核实 SG 请求完成状态"));
        let data = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let event: Value = serde_json::from_str(data.trim()).unwrap();
        assert_eq!(event["event"], "sg_completion");
        assert_eq!(event["cdb"], json!([0x0a, 1, 0, 0, 1, 0]));
        assert_eq!(event["ioctl_error"], libc::EIO);
        assert_eq!(event["requested_bytes"], 32);
        assert!(event["completion"].is_null() && event["response"].is_null());
    }

    #[test]
    fn raw_evidence_keeps_non_good_status_and_signed_residual() {
        let header = SgIoHdr {
            status: 2,
            masked_status: 1,
            host_status: 7,
            driver_status: 8,
            msg_status: 4,
            resid: -512,
            info: 5,
            duration: 47,
            sb_len_wr: 4,
            ..Default::default()
        };
        let actual = raw_completion(&header, &[0x72, 6, 0x29, 0, 99]);
        assert_eq!(
            actual,
            json!({"status": 2, "masked_status": 1, "msg_status": 4,
            "host_status": 7, "driver_status": 8, "residual": -512, "info": 5,
            "duration_ms": 47, "sb_len_wr": 4, "sense": [114, 6, 41, 0]})
        );
    }

    #[test]
    fn identifiers_require_exact_nonempty_field() {
        assert!(matches_id(b"TD8\0 ", "TD8"));
        for id in ["", "TD", "TD9", "TD8-OTHER"] {
            assert!(!matches_id(b"TD8 ", id));
        }
    }

    #[test]
    fn layout_is_32_complete_writes_and_one_filemark() {
        assert_eq!(std::mem::size_of::<SgIoHdr>(), 88);
        let size = size_bytes("256").unwrap();
        assert_eq!(size, 268435456);
        assert_eq!(BATCH, 16 * RECORD);
        assert_eq!(size, 32 * BATCH);
        assert_eq!(size / RECORD + 1, 513);
        assert_eq!(u32_at(&[0, 0x01, 0x02, 0x03, 0x04], 1), 0x01020304);
    }
}
