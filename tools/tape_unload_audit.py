"""离线核对固定分页受管归槽窗口。跟踪只能否定连续性，不能授予跳过实读的资格。"""
import errno
import json
from pathlib import Path
from dataclasses import dataclass
from decimal import Decimal
import re
from typing import Optional

from tape_audit_cli import AuditError, AuditParser, diagnostic, local_file
from tape_body_rate import CDB_LENGTHS, EVENT, RESULT
from tape_write_report import MIB, nanoseconds


INQUIRY_SERIAL = bytes.fromhex("12018000fc00")
DRIVE_INQUIRIES = (bytes.fromhex("120000006000"), INQUIRY_SERIAL, bytes.fromhex("120183100000"))
TEST_READY = bytes(6)
MODE_DEVICE = bytes.fromhex("5a001001000000008000")
LABEL_READ = bytes.fromhex("080001000000")


@dataclass(frozen=True)
class Command:
    start: int  # monotonic ns on this host
    end: int
    tid: int
    raw: bytes
    status: str

    def is_inquiry(self):
        return self.raw in DRIVE_INQUIRIES and self.status == GOOD


def parse_trace(lines, address):
    """完成事件可能在 IRQ 线程，按同一 HCTL 的完整 CDB 配对。"""
    expected = None
    count = 0
    previous = -1
    pending = {}
    commands = []
    for line in lines:
        if "LOST " in line and "EVENTS" in line:
            raise AuditError("丢失跟踪事件")
        if "entries-in-buffer/entries-written:" in line:
            header = re.search(r"entries-written: (\d+)/(\d+)", line)
            if expected is not None or not header or header[1] != header[2]:
                raise AuditError("跟踪缓冲区不完整")
            expected = int(header[1])
        if line.startswith("#") or not line.strip():
            continue
        count += 1
        match = EVENT.search(line)
        if not match:
            raise AuditError(f"无法识别第 {count} 条跟踪记录")
        stamp, phase, host, channel, target, lun, raw = match.groups()
        if ":".join((host, channel, target, lun)) != address:
            continue
        cdb = bytes.fromhex(raw)
        if not cdb or len(cdb) != CDB_LENGTHS.get(cdb[0] >> 5):
            raise AuditError("缺少完整 CDB")
        at = nanoseconds(stamp)
        if at < previous:
            raise AuditError("单机时钟倒退")
        previous = at
        if phase == "start":
            issuer = re.search(r"-(\d+)\s+\[\d+\]", line[:match.start()])
            if issuer is None or cdb in pending:
                raise AuditError("缺少发令线程或相同 CDB 并发，无法配对")
            pending[cdb] = at, int(issuer[1])
            continue
        result = RESULT.search(line, match.end())
        if cdb not in pending or not result:
            raise AuditError("缺少命令起点或完成状态")
        start, tid = pending.pop(cdb)
        if result.groups()[:3] != ("DRIVER_OK", "DID_OK", "COMMAND_COMPLETE"):
            raise AuditError("主机或驱动完成状态异常")
        commands.append(Command(start, at, tid, cdb, result[4]))
    if count != expected or pending or not commands:
        raise AuditError("指定地址的跟踪不完整或无匹配命令")
    return sorted(commands, key=lambda c: c.start)


# Capture policy for this lab. Reject sync uncertainty above 1 ms per
# endpoint and include both endpoints' margins in a cross-node comparison.
MARGIN_NS = 1_000_000


@dataclass(frozen=True)
class Clock:
    start: int
    wall_start: int
    end: int
    wall_end: int

    def __post_init__(self):
        if self.end <= self.start or self.wall_end <= self.wall_start or abs(
            (self.wall_end - self.wall_start) - (self.end - self.start)
        ) >= MARGIN_NS:
            raise AuditError("采集时钟倒退或偏移变化过大")

    def wall(self, ns):
        return self.wall_start + (ns - self.start) * (self.wall_end - self.wall_start) // (self.end - self.start)


def inspect_peer(commands, clock, start, end, probes):
    """Cover both clocks' error bounds. Include a CDB already in flight when the window opens."""
    low, high = start - 2 * MARGIN_NS, end + 2 * MARGIN_NS
    if (clock.wall_start > low or clock.wall_end < high
            or clock.wall(commands[0].start) > low or clock.wall(max(c.end for c in commands)) < high):
        raise AuditError("其他发令路径的跟踪未覆盖整个归槽窗口")
    window = [c for c in commands if clock.wall(c.end) >= low and clock.wall(c.start) <= high]
    return summarize(window, probes)


def summarize(commands, probes):
    other = [c for c in commands if c.tid not in probes or not c.is_inquiry()]
    return {
        "probes": len(commands) - len(other),
        "unexpected": len(other),
        "first_unexpected": None if not other else {
            "tid": other[0].tid, "cdb": other[0].raw.hex(), "status": other[0].status,
            "monotonic_ns": other[0].start,
        },
    }


LOAD = bytes.fromhex("1b0000000100")
UNLOAD = bytes.fromhex("1b0000000000")
SYNC = bytes.fromhex("100000000000")
LEADING_MARK = bytes.fromhex("100100000100")
TRAILING_MARK = bytes.fromhex("100000000100")
WRITE_VCI = tuple(bytes.fromhex(f"8d010000000000{part:02x}00000000004f0000") for part in (0, 1))
POSITION = bytes.fromhex("34000000000000000000")
SPACE_EOD = bytes.fromhex("110300000000")
FULL_STATUS = bytes.fromhex("5e030000000000040000")
VCR = bytes.fromhex("8c000000000000000009000002000000")
VCI = (bytes.fromhex("8c00000000000000080c000002000000"),
       bytes.fromhex("8c00000000000001080c000002000000"))
INDEX_READ = bytes.fromhex("080008000000")
FULL_INDEX_WRITE = bytes.fromhex("0a0008000000")
RESTORE_MODE = (bytes.fromhex("55100000000000001000"), bytes.fromhex("5a003f00000000001000"))
GOOD = "SAM_STAT_GOOD"
CHECK = "SAM_STAT_CHECK_CONDITION"
QUERIES = {FULL_STATUS, POSITION, VCR, *VCI, TEST_READY, MODE_DEVICE}


def locate(partition, block=None):
    return (bytes([0x92, 0x1a if block is None else 2, 0, partition])
            + (block or 0).to_bytes(8, "big") + bytes(4))


# SG 在结清前实读 DP 末端，结清后先核对原带位，再复核真实卷尾和 VCR。
LEGACY_DP_EXIT = [locate(1), POSITION, VCR, POSITION, VCR, UNLOAD]
SG_DP_EXIT = [locate(1), POSITION, VCR, POSITION, SPACE_EOD, POSITION, VCR, UNLOAD]


def check_dp_exit(raw):
    # 早期固定分页跟踪没有记录 LOCATE 之后的第一次查位，仍须在两次 VCR 之间查位。
    if SPACE_EOD not in raw and raw[-5:] == [locate(1), VCR, POSITION, VCR, UNLOAD]:
        return
    expected = SG_DP_EXIT if SPACE_EOD in raw else LEGACY_DP_EXIT
    if raw.count(SPACE_EOD) > 1 or raw[-len(expected):] != expected:
        raise AuditError("退带前 DP 实际卷尾复核不完整")


# TD8 idle poll after TEST UNIT READY: TapeAlert, write protection and both capacities.
POLL_QUERIES = tuple(bytes.fromhex(raw) for raw in (
    "4d006e00000000200000", "5a001100000000020000",
    "8c000000000000010001000002000000", "8c000000000000010000000002000000",
    "8c000000000000000001000002000000", "8c000000000000000000000002000000"))


def index_record(raw):
    if (len(raw) != 6 or raw[:2] != b'\x0a\x00' or raw[-1] != 0
            or not 0 < int.from_bytes(raw[2:5], "big") <= 524288):
        raise AuditError("缺少受支持的变长索引 WRITE")
    return raw


def check_index_writes(writes):
    """WRITE(6) 仅给出请求长度。仅末记录可短于 TD8 的 512 KiB。"""
    if not writes or any(c != FULL_INDEX_WRITE for c in writes[:-1]):
        raise AuditError("索引 WRITE 缺失或中间记录不完整")
    index_record(writes[-1])


def has_multi_index_read(commands):
    """两个标记加一条记录为旧格式上限。调用方先去除穿插的 PR 查询。"""
    count = 0
    for c in commands:
        if c.raw == INDEX_READ:
            count += 1
            if count > 3:
                return True
        elif c.raw != POSITION:
            count = 0
    return False


def index_read_statuses(reads, writes=None, *, leading_mark=True):
    """前驱链从数据起读，其他路径从前导标记起读。CHECK 本身不能证明标记或 ILI。"""
    start = 1 if leading_mark else 0
    if len(reads) < start+2 or any(c.raw != INDEX_READ for c in reads):
        raise AuditError("索引或文件标记读取不完整")
    if reads[-1].status != CHECK or (leading_mark and reads[0].status != CHECK):
        raise AuditError("文件标记读取缺少 CHECK CONDITION")
    statuses = tuple(c.status for c in reads[start:-1])
    if any(s != GOOD for s in statuses[:-1]):
        raise AuditError("索引中间记录读取状态异常")
    if writes is not None:
        if len(statuses) != len(writes):
            raise AuditError("索引写入与回读记录数不一致")
        if statuses[-1] != (GOOD if writes[-1] == FULL_INDEX_WRITE else CHECK):
            raise AuditError("索引末记录读取状态与写入请求长度不符")
    return statuses


def positioned_dp_statuses(lane, writes=None):
    """从 DP 起始标记的定位到尾标记查位，保留每条 READ 的实际顺序。"""
    raw = [c.raw for c in lane]
    if not raw or raw != [raw[0], POSITION] + [INDEX_READ, POSITION] * ((len(raw)-2)//2):
        raise AuditError("DP 索引定位、逐记录回读或带位不符")
    block = int.from_bytes(raw[0][4:12], "big")
    reads = lane[2::2]
    if not 4 <= block < 2**32-len(reads) or raw[0] != locate(1, block):
        raise AuditError("DP 索引位置或末端超出带位范围")
    return index_read_statuses(reads, writes)


@dataclass(frozen=True)
class HomeBoundary:
    opening: Command
    anchor: Command  # Examine every subsequent query up to the home opening.
    periodic_readback_ms: Optional[float] = None
    dp_statuses: Optional[tuple] = None
    dp_writes: Optional[list] = None


def periodic_dp_writes(before, *, direct_get=False):
    """只绑定与本次实读相邻的周期提交，区分两种已知属性查位次序。"""
    raw = [c.raw for c in before]
    commit = [TRAILING_MARK, POSITION, SYNC, VCR, *WRITE_VCI]
    endings = ([*VCI, VCR, POSITION], [POSITION, *VCI, VCR])
    if direct_get:
        endings = ([POSITION, *VCI, VCR, locate(1), POSITION],
                   [POSITION, *VCI, locate(1), POSITION, VCR])
    for checks in endings:
        if raw[-len(checks):] == checks:
            break
    else:
        raise AuditError("周期 DP 回读前缺少双区属性查验")
    prepare = [locate(1), POSITION, POSITION, LEADING_MARK]
    end_write = len(raw) - len(commit) - len(checks)
    record = end_write
    while record > 0 and raw[record-1][0] == 0x0a:
        record -= 1
    start = record - len(prepare)
    if start < 1 or raw[start:record] != prepare or raw[end_write:] != commit + checks:
        raise AuditError("周期 DP 下刷缺少卷尾定位或原始写入")
    writes = raw[record:end_write]
    check_index_writes(writes)
    return writes


def periodic_before_home(issued, opening):
    """Recognize one periodic Full immediately followed by home without a GET."""
    lane = [c for c in issued if c.raw != FULL_STATUS]
    i = lane.index(opening)
    writes = periodic_dp_writes(lane[:i])
    end = i + 2 + (len(writes)+2)*2
    statuses = positioned_dp_statuses(lane[i:end], writes)
    poll = [TEST_READY, *POLL_QUERIES]
    if [c.raw for c in lane[end:end+len(poll)]] != poll:
        poll = []
    next_home = [TEST_READY, MODE_DEVICE, VCR, VCR, *VCI, POSITION, opening.raw]
    sequence = poll + next_home
    if [c.raw for c in lane[end:end+len(sequence)]] != sequence:
        raise AuditError("周期 DP 回读与无 GET 归槽的边界不完整")
    last_position = lane[end-1]
    return HomeBoundary(opening=lane[end+len(sequence)-1], anchor=last_position, dp_statuses=statuses,
                        periodic_readback_ms=(last_position.end - opening.start) / 1e6)


def label_admission(before):
    expected = [TEST_READY, MODE_DEVICE, VCR, VCR, *VCI, locate(1, 2), LABEL_READ]
    return [c.raw for c in before[-len(expected):]] == expected


def home_start(issued, dp_full):
    """Allow one fixed GET, with or without a preceding periodic Full read."""
    moves = [c for c in issued if c.raw not in QUERIES]
    target = locate(1, dp_full)
    raw = [c.raw for c in moves]
    if target not in raw:
        raise AuditError("没有定位本代 DP Full")
    first = raw.index(target)
    # Separate loading and writing from the one optional GET. Look forward
    # from the last write, never backwards from a possibly repeated read.
    after_write = max((i+1 for i, c in enumerate(raw[:first]) if c[0] in (0x0a, 0x8d)), default=1)
    direct = [i for i in range(after_write, first)
              if raw[i][:4] == target[:4] and raw[i] != locate(1, 2)]
    end_read = first + 1
    while end_read < len(raw) and raw[end_read] == INDEX_READ:
        end_read += 1
    following = raw[end_read] if end_read < len(raw) else b""
    if not direct and following in (POLL_QUERIES[0], target):
        return periodic_before_home(issued, moves[first])
    prior = writes = None
    if following[:2] == b'\x92\x02':
        if direct or target not in raw[first+1:]:
            raise AuditError("GET 重复或缺少归槽 DP 复核")
        data_at = end_read
        start_read = issued.index(moves[first])
        if after_write > 1:
            writes = periodic_dp_writes([c for c in issued[:start_read] if c.raw != FULL_STATUS])
        if end_read - first > 4 or (writes and len(writes) > 1):
            lane = issued[start_read:issued.index(moves[data_at])]
            prior = positioned_dp_statuses([c for c in lane if c.raw != FULL_STATUS], writes)
        else:
            prior = index_read_statuses(moves[first+1:end_read], writes)
        start = raw.index(target, data_at)
    elif direct:
        data_at = direct[0]
        if after_write > 1:
            before = issued[:issued.index(moves[data_at])]
            writes = periodic_dp_writes([c for c in before if c.raw != FULL_STATUS], direct_get=True)
        start = first
    else:
        if INDEX_READ in raw[after_write:first] or any(c[:2] == b'\x08\x01' for c in raw[after_write:first]):
            raise AuditError("归槽前读取序列缺少原始定位")
        return HomeBoundary(opening=moves[first], anchor=moves[after_write-1])
    if any(c[:2] == b'\x08\x01' for c in raw[after_write:data_at]):
        raise AuditError("归槽前存在多次 GET")
    if raw[start-2:start] == [locate(1), SYNC]:
        start -= 2
        while start and raw[start-1] == INDEX_READ:
            start -= 1
    data = raw[data_at]
    block = int.from_bytes(data[4:12], "big")
    if data != locate(1, block) or not 4 <= block < dp_full:
        raise AuditError("GET 正文定位不在原 DP Full 之前")
    # Restrict the optional GET to the observed mode setup, read-only queries
    # and complete fixed batches supported by TapeDrive::read_fixed_batch.
    metadata = {*POLL_QUERIES, *RESTORE_MODE}
    sizes = {bytes.fromhex(f"08010000{n:02x}00"): n for n in (4, 8, 16)}
    body_end = start
    if raw[start-2:start] == [locate(1, 2), LABEL_READ]:
        window = issued[issued.index(moves[data_at])+1:issued.index(moves[start])]
        if not label_admission([c for c in window if c.raw != FULL_STATUS]):
            raise AuditError("GET 后的 DP 卷标准入核验不完整")
        body_end -= 2
    reads = [c for c in moves[data_at+1:body_end] if c.raw not in metadata]
    if not reads or any(c.status != GOOD or c.raw not in sizes for c in reads):
        raise AuditError("GET 正文命令缺失或不完整")
    end = block + sum(sizes[c.raw] for c in reads)
    if end > dp_full or (raw[start] == INDEX_READ and end != dp_full):
        raise AuditError("GET 结束位置与归槽时的 DP 读取方式不符")
    return HomeBoundary(opening=moves[start], anchor=moves[data_at], dp_statuses=prior, dp_writes=writes)


def first_dp_window(issued, boundary):
    """Include the first position check, even when followed by a seek."""
    # Include every query since the GET seek, even if a later metadata
    # query separates two checks. Exclude only the GET mode restoration.
    lane = [c for c in issued if c.raw != FULL_STATUS and c.start >= boundary.anchor.end]
    at = lane.index(boundary.opening)
    label_first = boundary.opening.raw != INDEX_READ and label_admission(lane[:at])
    if label_first:
        del lane[at-2:at]
    first, last = checked_dp_window(lane, boundary.opening)
    return first.start, (last.end - first.start) / 1e6 if last else None, label_first


def checked_dp_window(lane, opening):
    """从原 DP 预查或首次定位开始核对，兼容无预查的早期轨迹。"""
    in_place = opening.raw == INDEX_READ
    before = lane[:lane.index(opening)]
    pair = next((i for i, c in enumerate(before) if c.raw in VCI), len(before))
    positions = [i for i, c in enumerate(before[:pair]) if c.raw == POSITION]
    if positions:
        pos = positions[0]
        if (len(positions) != 1 or pos < 3 or before[pos-3].raw[:2] != b'\x08\x01'
                or tuple(c.raw for c in before[pos-2:pos]) != RESTORE_MODE):
            raise AuditError("DP 身份核验前存在无法归属的带位检查")
    checked = False
    if pair < len(before):
        if not pair or before[pair-1].raw != VCR:
            raise AuditError("DP 读取前缺少 VCR")
        checks = [c.raw for c in before[pair:]]
        if checks == [*VCI, POSITION]:
            checked = True
        elif checks != list(VCI):
            raise AuditError("DP 读取前的 VCI 或带位检查重复或中断")
    if in_place and not checked:
        raise AuditError("原位读取前缺少本次 VCR、VCI 或实际带位检查")
    start = before[-1] if checked else opening
    reads = lane[len(before):]
    if checked and not in_place and [c.raw for c in reads[1:3]] != [POSITION, INDEX_READ]:
        raise AuditError("DP 重新定位后缺少带位复核")
    # CDBs show when EOD was checked, not the returned position. Older
    # captures without a closing check cannot supply a duration.
    eod = next((i for i, c in enumerate(reads) if c.raw == locate(1)), None)
    if eod is None or eod+1 == len(reads) or reads[eod+1].raw != POSITION:
        if checked:
            raise AuditError("首次 DP 核验缺少 EOD 带位检查")
        return start, None
    return start, reads[eod+1]


def layout(issued, dp_full):
    """Recognize the fixed-paged same-generation path; never infer data from an opcode."""
    if not issued or not 4 <= dp_full <= 2**32-4 or issued[0].raw != LOAD or issued[-1].raw != UNLOAD:
        raise AuditError("缺少本次装卸窗口或原 DP Full 起点不合法")
    if any(a.end > b.start for a, b in zip(issued, issued[1:])):
        raise AuditError("原发令线程的命令发生重叠")
    boundary = home_start(issued, dp_full)
    in_place = boundary.opening.raw == INDEX_READ
    start, first_dp_ms, label_first = first_dp_window(issued, boundary)
    phase = [c for c in issued if c.start >= start]
    before = [c.raw for c in issued if c.start < start]
    for c in issued:
        if c.status != GOOD and not (c.status == CHECK and (c.raw[0] == 8 or c.raw == LOAD)):
            raise AuditError(f"装卸窗口命令异常 {c.raw.hex()} {c.status}")
    data_label, ip_label, returned, unload = fixed_home_moves(
        phase, dp_full, in_place, label_first=label_first, prior=boundary.dp_statuses,
        dp_writes=boundary.dp_writes)
    return {
        "load_status": issued[0].status,
        "prior_read_check_conditions": sum(c.raw[0] == 8 and c.status == CHECK for c in issued if c.start < start),
        "prior_label_locates": {"ip": before.count(locate(0, 2)), "dp": before.count(locate(1, 2))},
        "dp_opened_in_place": in_place,
        "first_dp_ms": first_dp_ms,
        "periodic_readback_ms": boundary.periodic_readback_ms,
        "dp_label_located": data_label is not None,
        "dp_label_locate_ms": (data_label.end - data_label.start) / 1e6 if data_label else None,
        "returned_to_dp": returned is not None,
        "final_dp_eod_recheck": any(c.raw == SPACE_EOD for c in phase),
        "home_partitions": [1, 0, 1] if returned else [1, 0],
        "ip_label_locate_ms": (ip_label.end - ip_label.start) / 1e6,
        "dp_return_locate_ms": (returned.end - returned.start) / 1e6 if returned else None,
        "unload_ms": (unload.end - unload.start) / 1e6,
        "full_to_unload_ms": (unload.end - start) / 1e6,
        "read_check_conditions": sum(c.status == CHECK for c in phase),
        "start_ns": start,
    }


def fixed_home_moves(phase, dp_full, in_place, *, label_first=False, prior=None, dp_writes=None):
    """复用从首次复核 DP 至退带的动作核对。调用方核对时间、状态和归槽起点。"""
    moves = [c for c in phase if c.raw not in QUERIES or c.raw[0] == 0x8c]
    # 早期单记录样本可能仅在首次 DP 读取时逐条查位。屏障后仍有查位的实读须完整核对。
    raw = [c.raw for c in phase if c.raw != FULL_STATUS]
    after_sync = raw.index(SYNC) + 1 if SYNC in raw else 0
    positioned = (label_first or (prior is not None and len(prior) > 1)
                  or sum(c.raw[0] == 0x0a for c in moves) > 1
                  or has_multi_index_read(moves) or MODE_DEVICE in raw
                  or any(raw[i] == INDEX_READ and raw[i+1] == POSITION
                         for i in range(after_sync, len(raw)-1)))
    if positioned:
        moves = [c for c in phase if c.raw != FULL_STATUS]
    at = 0

    def take(expected):
        nonlocal at
        if at >= len(moves) or moves[at].raw != expected:
            raise AuditError(f"归槽动作次序异常，第 {at+1} 个动作应为 {expected.hex()}")
        cmd = moves[at]
        at += 1
        return cmd

    def position():
        if positioned:
            take(POSITION)

    def full(partition, *, seek=True, writes=None, expected=None):
        cmd = take(locate(partition, dp_full if partition else 4)) if seek else None
        position()
        reads = []
        while at < len(moves) and moves[at].raw == INDEX_READ:
            reads.append(take(INDEX_READ))
            position()
        statuses = index_read_statuses(reads, writes)
        if expected is not None and statuses != expected:
            raise AuditError("同一索引复读记录数或状态不一致")
        if partition and dp_full + len(reads) >= 2**32:
            raise AuditError("DP Full 末端超出带位范围")
        take(locate(partition))
        position()
        return cmd, statuses

    if positioned and not in_place and moves[0].raw == POSITION:
        take(POSITION)
    _, dp = full(1, seek=not in_place, expected=prior, writes=dp_writes)
    position()
    take(SYNC)
    position()
    full(1, expected=dp)
    data_label = None
    if not label_first and at < len(moves) and moves[at].raw == locate(1, 2):
        data_label = take(locate(1, 2))
        take(LABEL_READ)
    ip_label = take(locate(0, 2))
    take(LABEL_READ)
    full(0)
    take(locate(0, 4))
    if positioned:
        take(MODE_DEVICE)
        position()
    take(LEADING_MARK)
    first_write = at
    while at < len(moves) and moves[at].raw[0] == 0x0a:
        at += 1
    writes = [c.raw for c in moves[first_write:at]]
    check_index_writes(writes)
    take(TRAILING_MARK)
    position()
    take(SYNC)
    position()
    # 早期紧凑序列缺少逐记录查位，仅能核对单记录动作。
    _, ip = full(0, writes=writes if positioned else None)
    take(VCR)
    for partition in (0, 1):
        take(VCI[partition])
        take(WRITE_VCI[partition])
        take(VCI[partition])
    full(0, expected=ip)
    returned = None
    if at < len(moves) and moves[at].raw == locate(1, dp_full):
        returned, _ = full(1, expected=dp)
    final = take(VCR)
    # 历史动作列表可能略去查位。用原序列复核末段，仅忽略 PR 查询。
    if label_first and (not returned or raw[-len(SG_DP_EXIT):] != SG_DP_EXIT):
        raise AuditError("卷标前置归槽缺少 DP 末端复核")
    position()
    if returned:
        check_dp_exit(raw)
        if SPACE_EOD in raw:
            take(SPACE_EOD)
            position()
    elif raw[-4:] != [VCR, POSITION, VCR, UNLOAD]:
        raise AuditError("退带前带位或 VCR 复核不完整")
    pre_unload = take(VCR)
    checks = {c.raw for c in phase if final.end <= c.start < pre_unload.start}
    if not {FULL_STATUS, POSITION}.issubset(checks):
        raise AuditError("缺少卸载前预留或位置复核")
    unload = take(UNLOAD)
    if at != len(moves):
        raise AuditError("退带后存在额外动作")
    return data_label, ip_label, returned, unload


def report(paths, owner, tid, dp_full):
    nodes = {node: (commands, clock, probes) for node, commands, clock, probes in paths}
    if len(paths) != 3 or len(nodes) != 3 or owner not in nodes or tid <= 0:
        raise AuditError("需要三个独立节点及原发令线程")
    commands, clock, probes = nodes[owner]
    issued = [c for c in commands if c.tid == tid]
    if [c.raw for c in issued if c.raw[0] == 0x1b] != [LOAD, UNLOAD]:
        raise AuditError("需要同一线程的一次 LOAD 和一次 UNLOAD")
    loaded = next(i for i, c in enumerate(issued) if c.raw == LOAD)
    unloaded = next(i for i, c in enumerate(issued) if c.raw == UNLOAD)
    issued = issued[loaded:unloaded+1]
    start, end = issued[0].start, issued[-1].end
    if clock.start > start or end > clock.end:
        raise AuditError("时钟采样未覆盖装卸窗口")
    facts = layout(issued, dp_full)
    home_start = facts.pop("start_ns")

    def window(first):
        local = summarize([c for c in commands if c.tid != tid and c.end >= first and c.start <= end], probes)
        peers = {name: inspect_peer(cs, sync, clock.wall(first), clock.wall(end), allowed)
                 for name, (cs, sync, allowed) in nodes.items() if name != owner}
        return {"other_local_tid": local, "peers": peers,
                "unexpected": local["unexpected"] + sum(p["unexpected"] for p in peers.values())}

    return {"owner": owner, "issuer_tid": tid, "dp_full_block": dp_full,
            "layout": facts, "load_through_unload": window(start),
            "dp_full_through_unload": window(home_start),
            "authorization": False,
            "limits": "离线发令统计，不能证明同线程句柄唯一、介质内容、PR 归属或执行时排他性。"}


def stamp(text):
    match = re.fullmatch(r"\((\d+), (\d+), (\d+), (\d+)\)", text.partition("\n")[0])
    if not match or not re.search(r"(?m)^Leap status\s*: Normal\s*$", text):
        raise AuditError("缺少同步的 mono 与实时时钟采样")
    width, a, wall, b = map(int, match.groups())
    if width != b - a or width > 10_000:
        raise AuditError("时钟采样误差过大")

    def seconds(key):
        sample = re.search(rf"(?m)^{key}\s*:\s*([+-]?\d+\.\d+) seconds", text)
        if not sample:
            raise AuditError(f"缺少时钟误差项 {key}")
        return abs(Decimal(sample[1]))

    bound = seconds("Root delay") / 2 + seconds("Root dispersion") + seconds("System time")
    if bound * 1_000_000_000 + width >= MARGIN_NS:
        raise AuditError("跨节点时钟误差过大")
    return (a+b)//2, wall


def counter_window(commands, first, last, probes):
    """Both samples must be idle cuts on one HCTL, in the trace clock domain."""
    if any(len(row) != 5 or any(type(v) is not int or v < 0 for v in row)
           for row in (first, last)):
        raise AuditError("内核计数快照无效")
    start, req, done, err, tmo = first
    end, req2, done2, err2, tmo2 = last
    if (start >= end or req != done or req2 != done2 or req2 <= req or
            (err, tmo) != (err2, tmo2)):
        raise AuditError("存在在途请求、错误、超时、计数回绕或空样本")
    if not commands or commands[0].start >= start or max(c.end for c in commands) <= end:
        raise AuditError("跟踪首尾事件未覆盖内核计数快照")
    window = []
    for cmd in commands:
        if cmd.end < start or cmd.start > end:
            continue
        if cmd.start <= start or cmd.end >= end:
            raise AuditError("命令跨越采样边界")
        window.append(cmd)
    if len(window) != req2 - req:
        raise AuditError("计数与配对的 CDB 数量不符")
    return {**summarize(window, probes), "requests": req2-req, "completed": done2-done,
            "duration_ms": (end-start)/1e6}


def captured_command(commands, tid, expected, start, stop):
    """按发令线程核对一次独立调用，ftrace 微秒时间戳在两端各留一微秒。"""
    issued = [c for c in commands if c.tid == tid]
    if len(issued) != 1:
        raise AuditError("采集发令线程无法唯一匹配")
    cmd = issued[0]
    if (cmd.raw != expected or cmd.status != GOOD
            or not start + 1000 < cmd.start < cmd.end < stop - 1000):
        raise AuditError("采集命令、状态或单调时钟区间不匹配")
    return cmd


def exclusive_inquiry(data, commands):
    """只核对受控的第二次打开和一次跨入口查询，不能证明设备排他。"""
    held, samples = data["exclusive"], data.get("samples")
    if (not isinstance(held, dict) or not isinstance(held.get("sg"), str)
            or not re.fullmatch(r"sg[0-9]+", held["sg"])
            or type(held.get("second_errno")) is not int or held["second_errno"] != errno.EBUSY
            or not isinstance(samples, list) or len(samples) != 1
            or not isinstance(samples[0], list) or len(samples[0]) != 5):
        raise AuditError("缺少 sg 独占打开对照或唯一的 bsg 样本")
    start, stop = held.get("start_ns"), held.get("stop_ns")
    if (type(start) is not int or type(stop) is not int
            or not data["first"][0] < start < stop < data["last"][0]):
        raise AuditError("sg 独占窗口不在内核计数窗口内")

    path, tid, rc, diagnostic, response = samples[0]
    if (not re.fullmatch(r"[0-9]+(:[0-9]+){3}", data["hctl"]) or path != "/dev/bsg/" + data["hctl"]
            or type(tid) is not int or tid <= 0 or tid in data["probe_ids"]
            or type(data.get("pid")) is not int or data["pid"] <= 0 or tid == data["pid"]
            or type(rc) is not int or rc != 0):
        raise AuditError("bsg 路径、发令线程或退出状态不符")
    if not isinstance(response, str) or not re.fullmatch(r"(?:[0-9a-fA-F]{2}){5,252}", response):
        raise AuditError("bsg 序列号响应缺失或超出分配长度")
    page = bytes.fromhex(response)
    if (page[:2] != b"\x01\x80" or int.from_bytes(page[2:4], "big") != len(page) - 4
            or not re.fullmatch(rb"[!-~]+", page[4:]) or page[4:].decode("ascii") != data["serial"]):
        raise AuditError("bsg VPD 80h 响应与驱动器身份不符")

    success = f"SCSI Status: Good \n\nWriting {len(page)} bytes of data to stdout\n"
    if diagnostic not in ("", success):
        raise AuditError("bsg 查询诊断与成功状态或响应长度不符")
    cmd = captured_command(commands, tid, INQUIRY_SERIAL, start, stop)
    return {"sg": held["sg"], "second_open_busy": True, "bsg_inquiry_tid": tid,
            "held_ms": (stop-start)/1e6, "inquiry_ms": (cmd.end-cmd.start)/1e6}


def sample(path):
    data = json.loads(local_file(path, 32*MIB).read_text())
    if not isinstance(data, dict) or not all(
        isinstance(data.get(k), str) and data[k] for k in ("serial", "hctl", "trace")
    ):
        raise AuditError("缺少驱动器序列号、SCSI 地址或跟踪")
    probes = data.get("probe_ids")
    if not isinstance(probes, list) or not probes or any(type(v) is not int or v <= 0 for v in probes):
        raise AuditError("缺少经实测确认的服务探测线程")
    commands = parse_trace(data["trace"].splitlines(), data["hctl"])
    stats = counter_window(commands, data["first"], data["last"], set(probes))
    if "exclusive" in data:
        stats["sg_exclusive"] = exclusive_inquiry(data, commands)
    return {**stats, "serial": data["serial"], "hctl": data["hctl"], "authorization": False}


def main():
    cli = AuditParser(description=__doc__)
    modes = cli.add_subparsers(dest="mode", required=True)
    sample_cli = modes.add_parser("sample", help="核实同一 HCTL 的空闲探测及内核请求计数")
    sample_cli.add_argument("file", type=Path, metavar="样本.json", help="含原始跟踪和两次计数快照的本地样本")
    parser = modes.add_parser("home", help="分析三节点完整装卸跟踪")
    parser.add_argument("--path", nargs=4, action="append", required=True,
                        metavar=("节点", "H:C:T:L", "前缀", "线程表"),
                        help="每节点一组 前缀.trace、前缀.start、前缀.end 及原服务线程表")
    parser.add_argument("--owner", required=True, metavar="节点", help="实际执行归槽的节点名")
    parser.add_argument("--tid", required=True, type=int, help="由独立线程表确认的发令 TID")
    parser.add_argument("--dp-full", required=True, type=int, metavar="块号", help="本代 DP Full 起始文件标记块号")
    args = cli.parse_args()
    try:
        if args.mode == "sample":
            result = sample(args.file)
            print(json.dumps(result, ensure_ascii=False, indent=2))
            return int(result["unexpected"] != 0)
        paths, seen = [], set()
        for node, address, prefix, tids in args.path:
            path = local_file(Path(prefix + ".trace"), 128*MIB)
            stat = path.stat()
            identity = (stat.st_dev, stat.st_ino)
            if identity in seen:
                raise AuditError("节点不可重复使用同一份跟踪")
            seen.add(identity)
            begin = stamp(local_file(Path(prefix + ".start"), MIB).read_text())
            end = stamp(local_file(Path(prefix + ".end"), MIB).read_text())
            tasks = {}
            for line in local_file(Path(tids), MIB).read_text().splitlines():
                number, name = line.split(maxsplit=1)
                if int(number) <= 0 or int(number) in tasks:
                    raise AuditError("线程表包含无效或重复 TID")
                tasks[int(number)] = name
            if node == args.owner and not tasks.get(args.tid, "").startswith("ltfsd-drive-"):
                raise AuditError("原发令线程与服务进程线程表不符")
            probes = {i for i, name in tasks.items() if name == "ltfsd-drive-pro"}
            if not probes or (node == args.owner and args.tid in probes):
                raise AuditError("缺少探测线程或与执行线程冲突")
            with path.open() as stream:
                paths.append((node, parse_trace(stream, address), Clock(*begin, *end), probes))
        result = report(paths, args.owner, args.tid, args.dp_full)
    except (ValueError, OSError, KeyError, TypeError, IndexError) as error:
        cli.exit(2, f"无法核对归槽样本，{diagnostic(error)}\n")
    print(json.dumps(result, ensure_ascii=False, indent=2))
    if result["layout"]["load_status"] != GOOD:
        return 2
    return int(result["load_through_unload"]["unexpected"] != 0)


if __name__ == "__main__":
    raise SystemExit(main())
