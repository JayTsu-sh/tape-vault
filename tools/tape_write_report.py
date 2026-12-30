"""从隔离写、受管写的 SCSI 跟踪及逐文件 PUT / 版本 GET 记录生成离线诊断。"""
import argparse
from collections import Counter, defaultdict
import json
import re
from pathlib import Path

from tape_body_rate import completed

MIB = 1 << 20
SECOND = 10**9
BARRIER = bytes.fromhex("10 00 00 00 00 00")
# 只接受已知不移动带位的辅助命令。未知 CDB 不能为连续追加作证。
NON_MOTION = {0x00, 0x03, 0x12, 0x15, 0x1a, 0x1e, 0x44, 0x4d,
              0x55, 0x5a, 0x5e, 0x5f, 0x8c, 0x8d}


# (每个逻辑文件的有效字节, 分段数)，分段不单独累计正文。
FILE = 256 * MIB
WORKLOADS = {
    "single256": [(FILE, 1)],
    "single2g": [(8 * FILE, 1)],
    "multi": [(FILE, 1)] * 8,
    "range": [(8 * FILE, 8)],
    "mixed": [(FILE, 1)] * 4 + [(4 * FILE, 4)],
}


class EvidenceFailure(ValueError):
    """已知数据或可靠性错误，不能仅丢弃该轮。"""


def integer(value, minimum=0):
    if type(value) is not int or not minimum <= value < 2**63:
        raise ValueError(f"需提供不小于 {minimum} 的 64 位整数")
    return value


def nanoseconds(ts):
    seconds, fraction = ts.split(".")
    if len(fraction) > 9:
        raise ValueError("跟踪时间精度超过纳秒")
    return integer(int(seconds) * SECOND + int(fraction.ljust(9, "0")))


def local_file(path, limit):
    if not path.is_file() or path.stat().st_size > limit:
        raise ValueError(f"需要不超过 {limit} 字节的本地普通文件")
    return path


def trace_lines(path):
    events = 0
    stats = None
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            match = re.search(r"entries-in-buffer/entries-written:\s*(\d+)/(\d+)", line)
            if match:
                if stats is not None:
                    raise ValueError("重复跟踪头")
                stats = tuple(map(int, match.groups()))
            if "scsi_dispatch_cmd_" in line:
                events += 1
            yield line
    if stats != (events, events):
        raise ValueError("需要完整独立的 SCSI 跟踪")


def window(path, run, expected, managed):
    first = last = barrier = verified = None
    last_write_start = minimum_commit = None
    barrier_start = position_start = None
    checkpoints = []
    issues = []
    record = run.get("record_bytes")
    ready = False
    layout = []
    calls = Counter()
    setup = {}
    records = write_ns = longest = barriers = barrier_ns = group_gap_ns = 0
    for cdb, start, end, ok in completed(trace_lines(path), label(run["address"]), nanoseconds):
        if not ok or cdb[0] == 0x1b:
            raise EvidenceFailure("命令失败或跟踪包含装卸")
        calls[cdb[0]] += 1
        if managed and first is None and cdb[0] != 0x0a:
            entry = setup.setdefault(f"{cdb[0]:02x}", dict(count=0, ns=0))
            entry["count"] += 1
            entry["ns"] += end - start
        if cdb[0] == 0x34:
            ready = True
            if barrier is not None and verified is None:
                position_start, verified = start, end
                checkpoints.append((end - first, records))
                # 每份成功正文至少跨越所在组的末条 WRITE 和随后的屏障、验位。
                bound = end - last_write_start
                minimum_commit = bound if minimum_commit is None else min(minimum_commit, bound)
        elif cdb[0] == 0x0a:
            if not ready or cdb[1] != 1 or end <= start:
                raise ValueError("须有初始验位和有效固定块 WRITE")
            if managed and barrier is not None and verified is None:
                raise ValueError("组间缺少屏障后验位")
            if barrier is not None and last is not None:
                group_gap_ns += start - last
            count = integer(int.from_bytes(cdb[2:5], "big"), 1)
            layout.append(count)
            records += count
            if first is None:
                first = start
            # 只记每个 256 MiB 边界所在 WRITE 的发令时刻，每轮最多八个。
            if managed and type(record) is int:
                while len(issues) * FILE < min(expected, records * record):
                    issues.append(start - first)
            last_write_start, last = start, end
            write_ns += end - start
            longest = max(longest, end - start)
            barrier = verified = None
        elif cdb[0] == 0x10:
            if last is None or barrier is not None:
                raise ValueError("屏障前没有新的正文 WRITE")
            if cdb != BARRIER and (managed or cdb != bytes.fromhex("10 00 00 00 01 00")):
                raise ValueError("无效正文屏障")
            barriers += 1
            barrier_ns += end - start
            barrier_start, barrier = start, end
            verified = None
        elif cdb[0] in (0x01, 0x08, 0x11, 0x2b, 0x91, 0x92):
            if first is not None or (cdb[0] in (0x01, 0x2b, 0x92) and cdb[1] & 1):
                raise ValueError("正文窗口包含带位移动或未等待完成的定位")
            ready = False
        elif cdb[0] not in NON_MOTION:
            raise ValueError("无法核实辅助命令对带位的影响")
    integer(record, 1)
    if records * record != expected or barrier is None or (managed and verified is None):
        raise ValueError("正文总量不符或缺少屏障、验位")
    # 同步点只取最后一组。较早的屏障与验位均已包含在组间间隙中。
    timing = None
    if managed:
        timing = dict(first_write_trace_ns=first, trace_before_write=setup, write_ns=write_ns,
                      intra_group_gap_ns=last - first - write_ns - group_gap_ns,
                      last_write_to_barrier_ns=barrier_start - last,
                      last_barrier_ns=barrier - barrier_start,
                      barrier_to_position_ns=position_start - barrier,
                      final_position_ns=verified - position_start)
    return (record, layout), dict(span_ns=last - first, end_to_end=timing,
                                  min_commit_ns=minimum_commit,
                                  durable_ns=(verified if managed else barrier) - first,
                                  gap_ns=last - first - write_ns, barriers=barriers,
                                  group_gap_ns=group_gap_ns, barrier_ns=barrier_ns,
                                  slowest_ns=longest, writes=len(layout), pr_in=calls[0x5e],
                                  inquiry=calls[0x12], position=calls[0x34]), checkpoints, issues


def label(value):
    if not isinstance(value, str) or not value.strip() or len(value) > 256:
        raise ValueError("需要非空标识")
    return value


def check_client(client):
    if client["status"] != "ok":
        integer(client["bytes"], 1)
        return
    fields = ("key", "version", "sha256", "bytes")
    failures, incomplete = [], []
    records = [("PUT", client)]
    get = client.get("get")
    if isinstance(get, dict):
        records.append(("GET", get))
        if any(k in get and k in client and get[k] != client[k]
               and (k != "bytes" or (get[k] is not None and client[k] is not None))
               for k in fields):
            failures.append("版本 GET 与 PUT 的标识、版本、长度或 SHA-256 不符")
    else:
        incomplete.append("缺少版本 GET")
    # 分别核对两侧的已知值。另一字段或整份 GET 缺失也不能掩盖坏摘要。
    for source, record in records:
        for field in fields:
            value = record.get(field)
            if value is None:
                incomplete.append(f"{source} 缺少 {field}")
            elif field == "sha256":
                if not isinstance(value, str) or not re.fullmatch("[0-9a-f]{64}", value):
                    failures.append(f"{source} 的 SHA-256 无效")
            else:
                try:
                    if field == "bytes":
                        integer(value, 1)
                    else:
                        label(value)
                except ValueError as error:
                    incomplete.append(f"{source} {field} {error}")
    parts, end = client.get("part_windows"), client.get("end_ns")
    count = client.get("parts")
    if type(count) is int and count == 1 and parts:
        failures.append("普通文件不能含非空 part_windows")
    if isinstance(parts, list) and type(end) is int and 0 <= end < 2**63:
        if any(isinstance(p, dict) and type(p.get("start_ns")) is int
               and end <= p["start_ns"] < 2**63 for p in parts):
            failures.append("分段发起时间不早于文件成功时间")
    length = timing_length(client)
    if length is not None and part_coverage(client) > length:
        failures.append("分段覆盖超过已知文件长度")
    if failures or incomplete:
        raise (EvidenceFailure if failures else ValueError)("，".join(failures + incomplete))


def client_duration(client):
    return integer(integer(client["end_ns"]) - integer(client["start_ns"]), 1)


def elapsed_ns(clients):
    return max(c["end_ns"] for c in clients) - min(c["start_ns"] for c in clients)


def peak_concurrency(intervals):
    # 半开区间，结束与下一次开始同刻时不重叠。
    events = [(c["start_ns"], 1) for c in intervals] + [(c["end_ns"], -1) for c in intervals]
    active = peak = 0
    for _, change in sorted(events):
        active += change
        peak = max(peak, active)
    return peak


def diagnostics(run):
    clients = run["clients"]
    waits, admitted, yields = [], [], []
    reasons = Counter()
    for c in clients:
        if c.get("admitted") is not None:
            value = c["admitted"]
            if (type(value) is not bool or (value and c["status"] == "rejected")
                    or (not value and c["status"] == "ok")):
                raise ValueError("准入记录与客户端结果矛盾")
            admitted.append(value)
        if c["status"] == "rejected":
            reasons[label(c["reason"])] += 1
        if c.get("queue_ns") is not None:
            wait = integer(c["queue_ns"])
            if wait > c["end_ns"] - c["start_ns"]:
                raise ValueError("排队时长超出请求窗口")
            waits.append(wait)
        if c.get("yields") is not None:
            yields.append(integer(c["yields"]))

    def complete(values, aggregate):
        return aggregate(values) if len(values) == len(clients) else None

    keys = ("buffer_peak_bytes", "rss_peak_bytes", "inflight_peak_bytes", "checkpoint_ns", "unload_ns")
    observed = {key: integer(run[key]) if run.get(key) is not None else None for key in keys}
    return dict(**observed, admitted=complete(admitted, sum), rejections=reasons,
                queue_ns=complete(waits, sum), max_queue_ns=complete(waits, max),
                yields=complete(yields, sum))


def app_copies(runs, payload):
    """只归一化覆盖全部有效轮次的应用层观测。"""
    stages = ("receive", "reorder", "digest", "submit")
    kinds = ("necessary", "extra")
    totals = defaultdict(Counter)
    for run in runs:
        for stage, by_kind in run.get("copies", {}).items():
            if stage not in stages:
                raise ValueError("未知复制阶段")
            for kind, observation in by_kind.items():
                if kind not in kinds:
                    raise ValueError("未知复制分类")
                size, calls = integer(observation["bytes"]), integer(observation["calls"])
                if bool(size) != bool(calls) or size < calls:
                    raise ValueError("复制字节与次数矛盾")
                totals[stage, kind].update(bytes=size, calls=calls, observed=1)

    def normalized(total):
        if total["observed"] != len(runs) or not payload:
            return None
        return dict(bytes=total["bytes"], calls=total["calls"],
                    bytes_per_GiB=total["bytes"] * (1 << 30) / payload,
                    calls_per_GiB=total["calls"] * (1 << 30) / payload)

    return {stage: {kind: normalized(totals[stage, kind]) for kind in kinds} for stage in stages}


def supply_window(client):
    """按客户端时钟估计首字节和最后一段最早可供数的时刻。"""
    client_duration(client)
    ready = client["start_ns"]
    if client.get("queue_ns") is not None:
        ready += integer(client["queue_ns"])
    parts = client.get("part_windows")
    latest = ready
    if isinstance(parts, list):
        for part in parts:
            start = part.get("start_ns") if isinstance(part, dict) else None
            if type(start) is not int or not client["start_ns"] <= start < client["end_ns"]:
                continue
            if part.get("offset") == 0:
                ready = max(ready, start)
            latest = max(latest, start)
    return ready, latest, client["end_ns"]


def write_start_ranges(trace, clients, supply, first, last, drift):
    """每个已排文件子集，保留首条 WRITE 在客户端时钟上的所有可行区间。"""
    (record, _), _, checkpoints, issues = trace
    # 单文件可有额外同步，仍须等完整文件的尾部验位。多文件以完整成员组提交。
    if len(clients) == 1:
        checkpoints = checkpoints[-1:]
    if len(checkpoints) > len(clients):
        return {}
    # 固定负载至多八个文件。同一下界只需保留最大的上界。
    states = [{} for _ in range(1 << len(clients))]
    states[0][first] = last
    for mask in range(len(states) - 1):
        intervals = states[mask]
        if not intervals:
            continue
        base = sum(c["bytes"] for i, c in enumerate(clients) if mask & (1 << i))
        verified, tail = next((t, n * record) for t, n in checkpoints if n * record > base)
        for i, client in enumerate(clients):
            if mask & (1 << i) or base + client["bytes"] > tail:
                continue
            lower = supply[i + 1][0] - issues[base // FILE]
            if client["parts"] > 1:
                for part in client["part_windows"]:
                    slot = (base + part["offset"]) // FILE
                    lower = max(lower, part["start_ns"] - issues[slot])
            upper = client["end_ns"] - verified
            choices = states[mask | (1 << i)]
            for low, high in intervals.items():
                start, end = max(low, lower - drift), min(high, upper)
                if start <= end:
                    choices[start] = max(choices.get(start, end), end)
    return states[-1]


def timing_file(client, size, count):
    # 缺少分段信息时仍核对整文件，只有确定的分段起点才能收紧时限。
    parts = client.get("part_windows")
    starts = []
    if count > 1 and isinstance(parts, list) and len(parts) <= count:
        for part in parts:
            if not isinstance(part, dict):
                continue
            offset, start = part.get("offset"), part.get("start_ns")
            if (type(offset) is int and 0 <= offset < size and offset % FILE == 0
                    and type(start) is int and client["start_ns"] <= start < client["end_ns"]):
                starts.append(part)
    return dict(bytes=size, parts=count, part_windows=starts, end_ns=client["end_ns"])


def timing_length(client):
    """原记录缺长度时，仅同一文件版本的回读能提供确切长度。"""
    size = client.get("bytes")
    if type(size) is int and 0 < size < 2**63:
        return size
    get = client.get("get")
    if isinstance(get, dict):
        try:
            if all(label(client.get(k)) == get.get(k) for k in ("key", "version")):
                return integer(get.get("bytes"), 1)
        except ValueError:
            pass
    return None


def part_coverage(client):
    """仅按已知分段末端确定长度下限，缺少时间戳时也不累加重复区间。"""
    parts = client.get("part_windows")
    covered = 0
    if isinstance(parts, list):
        for part in parts:
            if not isinstance(part, dict):
                continue
            offset, size = part.get("offset"), part.get("bytes")
            if (type(offset) is int and offset >= 0 and type(size) is int and size > 0
                    and offset + size < 2**63):
                covered = max(covered, offset + size)
    return covered


def timing_layouts(clients, workload):
    """只枚举符合已知字段的整组布局，不补齐原始证据。"""
    expected = WORKLOADS[workload]
    evidence = [(timing_length(c), c.get("parts"), part_coverage(c)) for c in clients]
    # 混合档只有一个大文件，轮换其归属即可覆盖五种布局。其余档位布局唯一。
    for index in range(len(expected) if workload == "mixed" else 1):
        layout = expected[index:] + expected[:index]
        if all(length in (None, size) and parts in (None, count) and covered <= size
               for (length, parts, covered), (size, count) in zip(evidence, layout)):
            yield [timing_file(c, *shape) for c, shape in zip(clients, layout)]


def within_verified_bytes(files, first, checkpoints, record):
    verified = confirmed = cursor = 0
    for client in sorted(files, key=lambda c: c["end_ns"]):
        elapsed = client["end_ns"] - first
        while cursor < len(checkpoints) and checkpoints[cursor][0] <= elapsed:
            verified = record * checkpoints[cursor][1]
            cursor += 1
        confirmed += max(timing_length(client) or 0, part_coverage(client))
        if confirmed > verified:
            return False
    return True


def clock_bounds(trace, clock):
    """同一跟踪时钟内的 MOVE 间隔无需客户端校时。"""
    if clock is None:
        return None
    if not isinstance(clock, dict):
        raise ValueError("跟踪时钟记录无效")
    timing = trace[1]["end_to_end"]
    first = timing["first_write_trace_ns"]
    if "move_start_ns" in clock:
        travel = first - integer(clock["move_start_ns"])
        if travel < 0:
            raise EvidenceFailure("装带 MOVE 晚于首条正文 WRITE")
        timing["move_to_write_ns"] = travel
        if not ({"client_minus_trace_ns", "uncertainty_ns"} & clock.keys()):
            return None
    offset = integer(clock["client_minus_trace_ns"], -(1 << 63))
    error = integer(clock["uncertainty_ns"])
    return first + offset - error, first + offset + error


def check_confirmations(trace, clients, supply, workload, problems, bounds):
    (record, _), metrics, checkpoints, _ = trace
    # 把每个事件放进校准区间。供数约束用发令上界，成功约束用验位下界。
    # 未校时仍按两个时钟上各自的原始时长核对。
    drift = 0
    if bounds is not None:
        drift = bounds[1] - bounds[0]
        verified = bounds[0] + checkpoints[0][0]
        for index, client in enumerate(clients, 1):
            if (isinstance(client, dict) and client.get("status") == "ok"
                    and type(client.get("end_ns")) is int and client["end_ns"] < verified):
                problems.append((f"客户端 {index}", EvidenceFailure("校准时钟显示首次验位前已报告成功")))
    shared = metrics["barriers"] == 1
    earliest = min((end for _, _, end in supply.values()), default=None)
    for index, (_, latest, end) in supply.items():
        if (earliest if shared else end) - latest + drift < metrics["min_commit_ns"]:
            problems.append((f"客户端 {index}", EvidenceFailure("供数后窗口短于最短持久化及验位时长")))
    if not supply or len(supply) != len(clients) or len(clients) != len(WORKLOADS[workload]):
        return
    # 从最早可能的验位时刻算出已持久化字节的上限。
    first = min(ready for ready, _, _ in supply.values()) - drift
    if earliest - first < checkpoints[0][0]:
        problems.append(("clients", EvidenceFailure("首次验位前已报告成功")))
    last = max(c["end_ns"] for c in clients) - metrics["durable_ns"]
    if first > last:
        problems.append(("clients", EvidenceFailure("供数窗口短于持久化及验位窗口")))
    layouts = list(timing_layouts(clients, workload))
    # 没有符合档位的布局时，至少核对已知长度的成功文件。
    bounded = [files for files in layouts or [clients]
               if within_verified_bytes(files, first, checkpoints, record)]
    if not bounded:
        problems.append(("clients", EvidenceFailure("累计成功字节超过持久化验位上限")))
    elif layouts:
        low, high = first, last
        if bounds is not None:
            # 发令上界已通过 drift 纳入排列核对，验位只能用区间起点。
            low, high = max(low, bounds[0]), min(high, bounds[0])
        if not any(write_start_ranges(trace, files, supply, low, high, drift) for files in bounded):
            source = "校准时钟与" if bounds is not None else ""
            problems.append(("clients", EvidenceFailure(source + "各文件供数、WRITE 和验位无法匹配同一时间线")))
    travel = metrics["end_to_end"].get("move_to_write_ns")
    if bounds is not None and travel is not None and bounds[1] - travel < min(c["start_ns"] for c in clients):
        problems.append(("clients", EvidenceFailure("校准时钟显示装带 MOVE 早于请求")))


def put_timeline(trace, run, supply, elapsed, payload, bounds):
    """未校时只相减时长。请求并发时使用整轮墙钟窗口。"""
    metrics = trace[1]
    timing = metrics["end_to_end"]
    timing.update(put_ns=elapsed, put_MB_s=payload * 1000 / elapsed,
                  outside_body_ns=max(0, elapsed - metrics["span_ns"]),
                  before_write_plus_after_verify_ns=max(0, elapsed - metrics["durable_ns"]),
                  before_write_ns=None, after_write_ns=None, after_verify_ns=None,
                  put_to_move_ns=None)
    timing.setdefault("move_to_write_ns", None)
    clients = run["clients"]
    release = min(c["start_ns"] for c in clients)
    ack = max(c["end_ns"] for c in clients)
    timing["files"] = [
        dict(client=i, bytes=c["bytes"], parts=c["parts"], queue_ns=c.get("queue_ns"),
             start_offset_ns=c["start_ns"] - release, ack_offset_ns=c["end_ns"] - release,
             duration_ns=client_duration(c))
        for i, c in enumerate(clients, 1)
    ]
    if bounds is None:
        return
    # 校时误差包含漂移。首写和验位的偏移可能不同，不能用一端收紧另一端。
    low, high = bounds
    ready = min(start for start, _, _ in supply.values())
    timing["before_write_ns"] = [max(ready, low) - release, high - release]
    travel = timing["move_to_write_ns"]
    if travel is not None:
        timing["put_to_move_ns"] = [max(0, v - travel - release) for v in bounds]
    for field, duration in (("after_write_ns", "span_ns"), ("after_verify_ns", "durable_ns")):
        timing[field] = [max(0, ack - start - metrics[duration]) for start in (high, low)]


def matched_windows(root, runs, workload, expected, seen):
    # 条件、漂移或其他观测缺失不能掩盖已知的数据与可靠性错误。
    problems = []
    traces = {}
    elapsed = None
    supply = {}
    clients = []
    try:
        clients = runs[1]["clients"]
        if not isinstance(clients, list):
            raise ValueError("缺少客户端记录")
        for index, client in enumerate(clients, 1):
            try:
                if client["status"] != "ok":
                    raise EvidenceFailure(f"PUT 未成功，状态 {client['status']}")
                check_client(client)
            except (KeyError, TypeError, ValueError) as error:
                problems.append((f"客户端 {index}", error))
            try:
                if client["status"] == "ok":
                    supply[index] = supply_window(client)
            except (KeyError, TypeError, ValueError) as error:
                problems.append((f"客户端 {index}", error))
        if clients and len(supply) == len(clients):
            elapsed = elapsed_ns(clients)
        check_workload(clients, workload)
    except (KeyError, TypeError, ValueError) as error:
        problems.append(("clients", error))

    valid_clients = not problems
    for name, run in zip(("before", "managed", "after"), runs):
        try:
            if run["verified"] is not True:
                raise EvidenceFailure("未核实位置、命令残差或可靠性")
        except (KeyError, TypeError, ValueError) as error:
            problems.append((name, error))
        try:
            path = (root / label(run["trace"])).resolve()
            if not path.is_relative_to(root):
                raise ValueError("跟踪文件须位于清单目录内")
            info = local_file(path, 32 * MIB).stat()
            identity = (info.st_dev, info.st_ino)
            if identity in seen:
                raise ValueError("同一跟踪不能重复计样")
            seen.add(identity)
            traces[name] = window(path, run, expected, managed=name == "managed")
        except (OSError, KeyError, ValueError, TypeError) as error:
            problems.append((name, error))
    if "managed" in traces:
        previous = len(problems)
        bounds = None
        try:
            bounds = clock_bounds(traces["managed"], runs[1].get("trace_clock"))
        except (KeyError, TypeError, ValueError) as error:
            problems.append(("managed", error))
        check_confirmations(traces["managed"], clients, supply, workload, problems, bounds)
        if valid_clients and len(problems) == previous:
            try:
                put_timeline(traces["managed"], runs[1], supply, elapsed, expected, bounds)
            except (KeyError, TypeError, ValueError) as error:
                problems.append(("managed", error))
    if problems:
        failure = any(isinstance(error, EvidenceFailure) for _, error in problems)
        reason = "，".join(f"{source} {error}" for source, error in problems)
        raise (EvidenceFailure if failure else ValueError)(reason)
    before, managed, after = traces["before"], traces["managed"], traces["after"]
    if not before[0] == managed[0] == after[0]:
        raise ValueError("对照记录或批次不匹配")
    return before[0], before[1]["span_ns"], managed[1], after[1]["span_ns"], elapsed


def check_workload(clients, workload):
    if len({c["key"] for c in clients}) != len(clients):
        raise EvidenceFailure("重复文件不能计入有效正文")
    if sorted((integer(c["bytes"], 1), integer(c["parts"], 1)) for c in clients) != WORKLOADS[workload]:
        raise ValueError("客户端文件或分段不匹配")
    if workload == "multi" and peak_concurrency(clients) < 2:
        raise ValueError("多文件缺少并发 PUT 观测")
    for client in clients:
        if client["parts"] == 1:
            continue
        parts = client.get("part_windows")
        if not isinstance(parts, list) or len(parts) != client["parts"]:
            raise ValueError("缺少各分段的请求窗口")
        offset = 0
        for part in parts:
            if integer(part["offset"]) != offset or integer(part["bytes"], 1) != FILE:
                raise ValueError("分段须按偏移连续覆盖，每段 256 MiB")
            offset += part["bytes"]
            if not (client["start_ns"] <= integer(part["start_ns"])
                    < integer(part["end_ns"]) <= client["end_ns"]):
                raise ValueError("分段窗口超出文件请求窗口")
        if offset != client["bytes"]:
            raise ValueError("分段未覆盖整个文件")
        if peak_concurrency(parts) < 2:
            raise ValueError("分段缺少并发观测")
        if workload == "mixed" and not any(
                part["start_ns"] < other["end_ns"] and other["start_ns"] < part["end_ns"]
                for other in clients if other["parts"] == 1 for part in parts):
            raise ValueError("混合负载缺少普通 PUT 与分段的重叠窗口")


def windows(root, pairs, drift_ppm, versions):
    groups = defaultdict(list)
    for index, pair in enumerate(pairs, 1):
        groups[label(pair["workload"])].append((index, pair))

    result = {}
    seen = set()
    for workload, rounds in groups.items():
        expected = sum(size for size, _ in WORKLOADS[workload])
        rows, invalid, valid_runs = [], [], []
        failed = False
        conditions = layout = None
        for index, pair in rounds:
            item = dict(pair=index)
            try:
                runs = [pair.get(name, {}) for name in ("before", "managed", "after")]
                actual, pre, managed, post, elapsed = matched_windows(
                    root, runs, workload, expected, seen)
                item.update(before_ns=pre, after_ns=post, drift=(pre - post) / post)
                signatures = [label(run["conditions"]) for run in runs]
                if conditions is None and len(set(signatures)) == 1:
                    conditions = signatures[0]
                if any(s != conditions for s in signatures):
                    raise ValueError("对照条件不匹配")
                if layout is not None and actual != layout:
                    raise ValueError("跨轮记录或批次不匹配")
                layout = actual
                if abs(pre - post) * 1_000_000 > drift_ppm * post:
                    raise ValueError("后置对照漂移超限")
                identities = {(c["key"], c["version"]) for c in pair["managed"]["clients"]}
                if versions.intersection(identities):
                    raise ValueError("同一文件版本不能跨轮次或档位重复计样")
                rows.append(dict(**item, **managed, **diagnostics(pair["managed"]), client_ns=elapsed,
                                 payload=expected))
                valid_runs.append(pair["managed"])
                versions.update(identities)
            except (OSError, KeyError, ValueError, TypeError) as error:
                failed |= isinstance(error, EvidenceFailure)
                invalid.append(dict(**item, reason=str(error)))

        def total(key):
            return sum(row[key] for row in rows)

        payload = total("payload") if rows else None
        body = total("span_ns")
        client = total("client_ns")
        baseline = total("before_ns")
        peaks = [row["buffer_peak_bytes"] for row in rows]
        meets = False if failed else None
        if len(rows) >= 3 and not invalid:
            # 每一对有效字节相同，直接交叉相乘，不使用显示精度。
            meets = 10 * baseline >= 9 * body
        result[workload] = dict(
            samples=len(rounds), valid=len(rows), invalid=invalid, rounds=rows,
            payload_bytes=payload, copies=app_copies(valid_runs, payload),
            buffer_peak_bytes=max(peaks) if peaks and None not in peaks else None,
            baseline_MB_s=payload * 1000 / baseline if rows else None,
            body_MB_s=payload * 1000 / body if rows else None,
            durable_MB_s=payload * 1000 / total("durable_ns") if rows else None,
            client_ns=client if rows else None,
            body_share=body / client if rows else None,
            client_MB_s=payload * 1000 / client if rows else None,
            ratio=baseline / body if rows else None, meets_90pct=meets)
    return result


def small_files(bucket, versions):
    size = integer(bucket["bytes"], 1)
    concurrency = integer(bucket["concurrency"], 1)
    mix = label(bucket["mix"])
    clients = bucket["clients"]
    hot = bucket["hot"]
    count = integer(bucket["expected"], 1)
    if size > MIB or type(hot) is not bool or len(clients) != count:
        raise ValueError("小文件档位或样本数不符")
    counts = Counter()
    success = []
    for client in clients:
        check_client(client)
        duration = client_duration(client)
        status = client["status"]
        if client["bytes"] != size or status not in ("ok", "failed", "unknown", "timeout", "rejected"):
            raise ValueError("小文件大小或状态不符")
        counts[status] += 1
        if status == "ok":
            identity = (client["key"], client["version"])
            if identity in versions:
                raise EvidenceFailure("小文件同一版本不能重复计样")
            versions.add(identity)
            success.append(duration)
    if peak_concurrency(clients) != concurrency:
        raise ValueError("小文件声明并发度与实测峰值不符")
    success.sort()

    # 失败、未确认、超时和拒绝都排在所有成功样本之后，不填入伪造的耗时。
    def percentile(percent):
        rank = (count * percent + 99) // 100
        return success[rank - 1] if rank <= len(success) else None

    p95 = percentile(95)
    return dict(**diagnostics(bucket), bytes=size, concurrency=concurrency, mix=mix, hot=hot,
                samples=count, counts=counts,
                p50_ns=percentile(50), p95_ns=p95, p99_ns=percentile(99),
                completed_s=len(success) * SECOND / elapsed_ns(clients),
                copies=app_copies([bucket], len(success) * size),
                meets_5s=(p95 is not None and p95 <= 5 * SECOND) if hot else None)


def reject_number(value):
    raise ValueError("计数、字节和纳秒必须使用有限整数")


def unique_fields(fields):
    data = dict(fields)
    if len(data) != len(fields):
        raise ValueError("清单存在重复字段")
    return data


def analyze(path):
    text = local_file(path, 8 * MIB).read_text(encoding="utf-8")
    data = json.loads(text, parse_float=reject_number, parse_constant=reject_number,
                      object_pairs_hook=unique_fields)
    environment = label(data["environment"])
    if environment not in ("synthetic", "software", "isolated_fdb", "simulator", "vtl", "td8"):
        raise ValueError("需要注明测量环境")
    pairs, buckets = data.get("pairs", []), data.get("small", [])
    if (not isinstance(pairs, list) or not isinstance(buckets, list) or not (pairs or buckets)
            or len(pairs) > 256 or len(buckets) > 512):
        raise ValueError("需要非空清单，最多 256 轮对照、512 个小文件档")
    drift = integer(data["drift_ppm"]) if pairs else None
    if drift is not None and drift >= 1_000_000:
        raise ValueError("漂移容差须小于 100%")
    versions = set()
    small = [small_files(bucket, versions) for bucket in buckets]
    if len({(r["bytes"], r["concurrency"], r["mix"], r["hot"]) for r in small}) != len(small):
        raise ValueError("同一小文件档须合并全部样本")
    return dict(environment=environment, hardware_acceptance=None, drift_ppm=drift,
                windows=windows(path.parent, pairs, drift, versions), small=small)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, help="离线测量清单 JSON")
    path = parser.parse_args().manifest
    try:
        print(json.dumps(analyze(path.resolve()), ensure_ascii=False, allow_nan=False, indent=2))
    except (OSError, ValueError, TypeError, AttributeError, KeyError, RecursionError) as error:
        parser.error(f"离线输入无效，{error}")


if __name__ == "__main__":
    main()
