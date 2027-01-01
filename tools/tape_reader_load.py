"""离线对照同卷两次只读装载的驱动器和介质计数。结果不提供免定位资格。"""
from dataclasses import dataclass
import json
from pathlib import Path
import re
import sys
from uuid import UUID

from tape_unload_audit import (
    CHECK, FULL_STATUS, GOOD, LOAD, POLL_QUERIES, POSITION, RESTORE_MODE, TEST_READY,
    UNLOAD, VCR as SERVICE_VCR, captured_command, locate, parse_trace,
)
from tape_write_report import MIB, local_file

LOG = bytes.fromhex("4d005400000000100000")
LOADS = bytes.fromhex("8c000000000000000003000010000000")
VENDOR = bytes.fromhex("8c000000000000000400000010000000")
SAMPLE_VCR = bytes.fromhex("8c000000000000000009000010000000")
SAMPLE = (FULL_STATUS, LOG, LOADS, VENDOR, SAMPLE_VCR, LOG, FULL_STATUS)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def number(raw):
    return int.from_bytes(raw, "big")


def descriptors(data, log):
    """LP14h 和 MAM 都按实际长度逐项解析，不能用现场样本的固定偏移。"""
    if log:
        require(data[:2] == b"\x14\x00", "设备统计页不符")
    require(len(data) >= 4 and number(data[2:4] if log else data[:4]) == len(data)-4,
            "返回长度与页头不符")
    header = 4 if log else 5
    fields = {}
    at = 4
    previous = -1
    while at < len(data):
        start = at + header
        require(start <= len(data), "参数头截断")
        key = number(data[at:at+2])
        end = start + number(data[at+3:start])
        require(end <= len(data) and key not in fields, "参数重复或截断")
        require(log or key > previous, "MAM 属性顺序无效")
        previous = key
        fields[key] = (data[at+2], data[start:end])
        at = end
    return fields


def field(fields, key, kind, size):
    fmt, value = fields.get(key, (None, b""))
    require(fmt == kind and len(value) == size, f"参数 {key:04x} 缺失、格式或长度不符")
    return value


def counter(fields, key, kind, size):
    value = number(field(fields, key, kind, size))
    require(0 < value < (1 << (size * 8))-1, f"参数 {key:04x} 为零或饱和")
    return value


def drive_counts(data):
    fields = descriptors(data, True)
    return counter(fields, 0, 3, 4), counter(fields, 12, 3, 4)


@dataclass(frozen=True)
class Snapshot:
    drive: int
    medium: int
    power: int
    vendor: bytes
    serial: bytes
    ip_generation: int
    vci: bytes
    reservation: bytes


def snapshot(responses):
    before, first, combined, ids, direct, last, after = responses
    require(before == after, "同次采样 PR 状态改变")
    drive, power = drive_counts(first)
    require((drive, power) == drive_counts(last), "查询介质期间驱动器计数变化")
    full, identity, fresh = (descriptors(page, False) for page in (combined, ids, direct))
    require([next(iter(m), None) for m in (full, identity, fresh)] == [3, 0x400, 9],
            "MAM 首个属性与采集请求不符")
    for key in (0x400, 0x401, 0x80c):
        require(full.get(key) == identity.get(key) == fresh.get(key), "合并查询与独立查询的身份或 VCI 不一致")
    medium = counter(full, 3, 0x80, 8)
    vendor = field(full, 0x400, 0x81, 8)
    serial = field(full, 0x401, 0x81, 32)
    require(all(re.fullmatch(rb"[ -~]+", s) and s.strip() for s in (vendor, serial)),
            "制造商或序列号无效")
    vcr = counter(fresh, 9, 0x80, 4)
    vci = field(full, 0x80c, 0, 70)
    require(vcr == counter(full, 9, 0x80, 4) and vci[0] == 8 and number(vci[1:9]) == vcr,
            "直接 VCR 与列表或 VCI 不一致")
    generation = number(vci[9:17])
    require(generation > 0 and number(vci[17:25]) == 5
            and vci[25:32] == b"\x00\x2bLTFS\0" and vci[-2:] == b"\0\x01"
            and re.fullmatch(rb"[a-f0-9-]{36}", vci[32:68]), "需受管 IP Full 的完整 VCI")
    try:
        volume = UUID(vci[32:68].decode("ascii"))
    except ValueError as error:
        raise ValueError("IP 卷 UUID 无效") from error
    require(volume.int and str(volume).encode() == vci[32:68], "卷 UUID 无效")
    return Snapshot(drive, medium, power, vendor, serial, generation, vci, before)


def capture_response(row, expected):
    require(isinstance(row, dict) and type(row.get("rc")) is int and row["rc"] == 0
            and row.get("cdb") == expected.hex(), "受控采集命令或退出状态不符")
    raw = row.get("data")
    require(isinstance(raw, str) and re.fullmatch(r"(?:[0-9a-f]{2}){1,4096}", raw), "响应数据无效")
    payload = bytes.fromhex(raw)
    # The collector stores only SHA256 of this test system's 56-byte FULL STATUS.
    size = len(payload)
    if expected == FULL_STATUS:
        require(size == 32, "缺少 PR 响应摘要")
        size = 56
    require(row.get("status") == f"SCSI Status: Good \n\nWriting {size} bytes of data to stdout\n",
            "设备诊断与长度不符")
    return payload


def check_reader(commands, load, unload, samples):
    """Only the observed fixed 8 MiB read between two IP label checks."""
    label = bytes.fromhex("080001000000")
    batch = bytes.fromhex("080100000400")
    queries = {FULL_STATUS, POSITION, TEST_READY, SERVICE_VCR, *POLL_QUERIES}
    motions = []
    for cmd in commands:
        if cmd.tid != load.tid:
            require(cmd.is_inquiry() or cmd.tid in samples, "存在未归属命令")
            continue
        if cmd in (load, unload):
            continue
        if cmd.end < load.start or cmd.start > unload.end:
            require(cmd.raw in (TEST_READY, FULL_STATUS) and
                    (cmd.status == GOOD or (cmd.raw == TEST_READY and cmd.status == CHECK)),
                    "原线程在装卸窗口之外出现未预期命令")
            continue
        require(load.end <= cmd.start < cmd.end <= unload.start, "命令与装卸边界重叠")
        require(cmd.status == GOOD or (cmd.raw == label and cmd.status == CHECK),
                "读卷命令状态未确认")
        if cmd.raw not in queries:
            motions.append(cmd)
    require(len(motions) >= 5, "缺少介质或正文读取")
    seek = motions[2].raw
    start = number(seek[4:12])
    require(start >= 4 and seek == locate(1, start), "正文定位分区或块号无效")
    checks = [locate(0, 2), label]
    mode = [RESTORE_MODE[1], *RESTORE_MODE]
    raw = [cmd.raw for cmd in motions]
    require(raw == checks + [seek, *mode] + [batch]*4 + list(RESTORE_MODE) + checks,
            "不符合只读冷召回及实读卷标的命令顺序")
    require(motions[-3].end < min(c.start for c in samples.values()) and
            max(c.end for c in samples.values()) < motions[-2].start, "采集不在正文结束和归槽定位之间")
    return [motions[1].status, motions[-1].status]


def unique_fields(pairs):
    result = dict(pairs)
    require(len(result) == len(pairs), "采集记录含重名字段")
    return result


def cycle(address, files):
    capture, trace = files
    rows = [json.loads(line, object_pairs_hook=unique_fields)
            for line in local_file(capture, MIB).read_text().splitlines()]
    require(len(rows) == 2*len(SAMPLE), "每次装载须采集两组完整数据")
    with local_file(trace, 128*MIB).open() as stream:
        commands = parse_trace(stream, address)
    bounds = [c for c in commands if c.raw[0] == 0x1b]
    require([c.raw for c in bounds] == [LOAD, UNLOAD] and bounds[0].status in (GOOD, CHECK)
            and bounds[-1].status == GOOD and bounds[0].tid == bounds[-1].tid,
            "需要同一线程的装载及成功退带")
    load, unload = bounds
    owner = [c for c in commands if c.tid == load.tid]
    require(all(a.end <= b.start for a, b in zip(owner, owner[1:])), "驱动器执行线程的命令重叠")
    previous = load.end
    payloads = []
    samples = {}
    for row, expected in zip(rows, SAMPLE * 2):
        payloads.append(capture_response(row, expected))
        tid, start, end = (row.get(k) for k in ("tid", "start", "end"))
        require(all(type(x) is int and x > 0 for x in (tid, start, end))
                and tid != load.tid and previous < start < end < unload.start, "采集时间或发令线程无效")
        samples[tid] = captured_command(commands, tid, expected, start, end)
        previous = end
    labels = check_reader(commands, load, unload, samples)
    first = snapshot(payloads[:len(SAMPLE)])
    require(first == snapshot(payloads[len(SAMPLE):]), "同次装载两组证据不符")
    return load, first, unload, labels


def compare(address, earlier, later):
    first_load, a, unload, first_labels = cycle(address, earlier)
    load, b, _, last_labels = cycle(address, later)
    require(unload.end < load.start, "两次装载窗口重叠或顺序错误")
    require((a.power, a.vendor, a.serial, a.vci, a.reservation)
            == (b.power, b.vendor, b.serial, b.vci, b.reservation), "跨装载的身份、卷头、上电或预留状态不同")
    return {"drive_load_delta": b.drive-a.drive, "medium_load_delta": b.medium-a.medium,
            "ip_generation": a.ip_generation, "authorization": False,
            "label_read_status": [first_labels, last_labels],
            "label_read_checks": [first_labels.count(CHECK), last_labels.count(CHECK)],
            "load_status": [first_load.status, load.status]}


def main(args):
    usage = "用法：tape_reader_load.py H:C:T:L 首次.jsonl 首次.trace 重装.jsonl 重装.trace"
    if args in (["-h"], ["--help"]):
        print(__doc__, usage, "每轮依次提供采样记录和同一驱动器的原始跟踪。", sep="\n")
        return 0
    if args[:1] == ["--"]:
        args = args[1:]
    if len(args) != 5 or not re.fullmatch(r"[0-9]+(?::[0-9]+){3}", args[0]):
        print("需要驱动器地址和两轮采集文件。", usage, sep="\n", file=sys.stderr)
        return 2
    address, *files = args
    try:
        first_cap, first_trace, second_cap, second_trace = map(Path, files)
        report = compare(address, (first_cap, first_trace), (second_cap, second_trace))
    except (OSError, UnicodeError, json.JSONDecodeError):
        print("无法读取本地采集文件，请检查路径、编码和 JSON 行。", file=sys.stderr)
        return 2
    except ValueError as error:
        print(f"无法核对装载采样，{error}", file=sys.stderr)
        return 2
    print(json.dumps(report, indent=2))
    return 2 if CHECK in report["load_status"] or any(report["label_read_checks"]) else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
