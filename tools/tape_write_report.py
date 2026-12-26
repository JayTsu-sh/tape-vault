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
    record = integer(run["record_bytes"], 1)
    first = last = barrier = verified = None
    ready = False
    layout = []
    calls = Counter()
    physical = write_ns = longest = barriers = barrier_ns = group_gap_ns = 0
    for cdb, start, end, ok in completed(trace_lines(path), label(run["address"]), nanoseconds):
        if not ok or cdb[0] == 0x1b:
            raise EvidenceFailure("命令失败或跟踪包含装卸")
        calls[cdb[0]] += 1
        if cdb[0] == 0x34:
            ready = True
            if barrier is not None and verified is None:
                verified = end
        elif cdb[0] == 0x0a:
            if not ready or cdb[1] != 1 or end <= start:
                raise ValueError("须有初始验位和有效固定块 WRITE")
            if managed and barrier is not None and verified is None:
                raise ValueError("组间缺少屏障后验位")
            if barrier is not None and last is not None:
                group_gap_ns += start - last
            count = integer(int.from_bytes(cdb[2:5], "big"), 1)
            layout.append(count)
            physical += record * count
            if first is None:
                first = start
            last = end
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
            barrier = end
            verified = None
        elif cdb[0] in (0x01, 0x08, 0x11, 0x2b, 0x91, 0x92):
            if first is not None or (cdb[0] in (0x01, 0x2b, 0x92) and cdb[1] & 1):
                raise ValueError("正文窗口包含带位移动或未等待完成的定位")
            ready = False
        elif cdb[0] not in NON_MOTION:
            raise ValueError("无法核实辅助命令对带位的影响")
    if physical != expected or barrier is None or (managed and verified is None):
        raise ValueError("正文总量不符或缺少屏障、验位")
    return (record, layout), dict(span_ns=last - first,
                                  durable_ns=(verified if managed else barrier) - first,
                                  gap_ns=last - first - write_ns, barriers=barriers,
                                  group_gap_ns=group_gap_ns, barrier_ns=barrier_ns,
                                  slowest_ns=longest, writes=len(layout), pr_in=calls[0x5e],
                                  inquiry=calls[0x12], position=calls[0x34])


def label(value):
    if not isinstance(value, str) or not value.strip() or len(value) > 256:
        raise ValueError("需要非空标识")
    return value


def check_client(client):
    size = integer(client["bytes"], 1)
    if client["status"] == "ok":
        get = client["get"]
        sha = label(client["sha256"])
        version = label(client["version"])
        if (get["key"] != label(client["key"])
                or not re.fullmatch("[0-9a-f]{64}", sha) or get["sha256"] != sha
                or get["version"] != version or integer(get["bytes"]) != size):
            raise EvidenceFailure("版本 GET 与 PUT 的版本、长度或 SHA-256 不符")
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


def matched_windows(root, runs, workload, expected, seen):
    # 条件、漂移或其他观测缺失不能掩盖已知的数据与可靠性错误。
    traces = []
    invalid = None
    try:
        elapsed = client_window(runs[1]["clients"], workload)
    except EvidenceFailure:
        raise
    except (KeyError, TypeError, ValueError) as error:
        invalid = error
    for index, run in enumerate(runs):
        try:
            if run["verified"] is not True:
                raise EvidenceFailure("未核实位置、命令残差或可靠性")
            path = (root / label(run["trace"])).resolve()
            if not path.is_relative_to(root):
                raise ValueError("跟踪文件须位于清单目录内")
            info = local_file(path, 32 * MIB).stat()
            identity = (info.st_dev, info.st_ino)
            if identity in seen:
                raise ValueError("同一跟踪不能重复计样")
            seen.add(identity)
            traces.append(window(path, run, expected, managed=index == 1))
        except EvidenceFailure:
            raise
        except (OSError, KeyError, ValueError, TypeError) as error:
            # 无效的前置样本不能阻止检查受管写及后置对照的命令错误。
            invalid = invalid or error
    if invalid:
        raise invalid
    if not traces[0][0] == traces[1][0] == traces[2][0]:
        raise ValueError("对照记录或批次不匹配")
    return traces[0][0], traces[0][1]["span_ns"], traces[1][1], traces[2][1]["span_ns"], elapsed


def client_window(clients, workload):
    for client in clients:
        if client["status"] != "ok":
            raise EvidenceFailure("PUT 未成功")
        check_client(client)
    if len({c["key"] for c in clients}) != len(clients):
        raise EvidenceFailure("重复文件不能计入有效正文")
    if sorted((c["bytes"], integer(c["parts"], 1)) for c in clients) != WORKLOADS[workload]:
        raise ValueError("客户端文件或分段不匹配")
    if workload == "multi" and peak_concurrency(clients) < 2:
        raise ValueError("多文件缺少并发 PUT 观测")
    for client in clients:
        if client["parts"] == 1:
            continue
        parts = client.get("part_windows")
        if not isinstance(parts, list) or len(parts) != client["parts"]:
            raise ValueError("缺少各分段的请求窗口")
        for part in parts:
            if not (client["start_ns"] <= integer(part["start_ns"])
                    < integer(part["end_ns"]) <= client["end_ns"]):
                raise ValueError("分段窗口超出文件请求窗口")
        if peak_concurrency(parts) < 2:
            raise ValueError("分段缺少并发观测")
        if workload == "mixed" and not any(
                part["start_ns"] < other["end_ns"] and other["start_ns"] < part["end_ns"]
                for other in clients if other["parts"] == 1 for part in parts):
            raise ValueError("混合负载缺少普通 PUT 与分段的重叠窗口")
    return elapsed_ns(clients)


def windows(root, pairs, drift_ppm):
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
                if elapsed < managed["durable_ns"]:
                    raise EvidenceFailure("客户端窗口短于持久化及验位窗口")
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
                rows.append(dict(**item, **managed, **diagnostics(pair["managed"]), client_ns=elapsed,
                                 payload=expected))
                valid_runs.append(pair["managed"])
            except (OSError, KeyError, ValueError, TypeError) as error:
                failed |= isinstance(error, EvidenceFailure)
                invalid.append(dict(**item, reason=str(error)))

        def total(key):
            return sum(row[key] for row in rows)

        payload = total("payload") if rows else None
        body = total("span_ns")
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
            client_MB_s=payload * 1000 / total("client_ns") if rows else None,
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
        duration = check_client(client)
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
                windows=windows(path.parent, pairs, drift), small=small)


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
