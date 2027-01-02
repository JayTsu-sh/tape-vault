"""按原归槽任务复核归槽阶段耗时。输入为脱离设备的命令和客户端记录。"""
import csv
import json
import re
from dataclasses import dataclass
from decimal import Decimal
from collections import Counter
from math import ulp
from pathlib import Path
from typing import Optional

from tape_audit_cli import AuditError, AuditParser, diagnostic, json_lines, local_file
from tape_unload_audit import (
    GOOD, LOAD, UNLOAD, SYNC, VCI, VCR, CHECK, CDB_LENGTHS, WRITE_VCI, QUERIES, INDEX_READ,
    LEADING_MARK, TRAILING_MARK, DRIVE_INQUIRIES, locate, index_record, check_index_writes,
    FULL_STATUS, TEST_READY, POLL_QUERIES, POSITION, MODE_DEVICE, LABEL_READ,
    index_read_statuses, has_multi_index_read, positioned_dp_statuses,
    checked_dp_window, fixed_home_moves, SPACE_EOD, check_dp_exit, LEGACY_DP_EXIT, SG_DP_EXIT,
)


def require(ok, message):
    if not ok:
        raise AuditError(message)


@dataclass(frozen=True)
class ClientWindow:
    total: Decimal
    submitted: Decimal
    succeeded: Decimal
    result: dict
    operation: str
    unload_role: Optional[str]
    first_settled: Optional[Decimal]
    last_unsettled_request: Optional[Decimal]


def unload_evidence(tasks, scenario, volume, result):
    """终态通常已删除 unload。只使用能绑定原卷和原命令的轮询证据。"""
    binding = {"volume": volume}
    for field, key in (("move_command", "move"), ("unload_command", "command")):
        if field in result:
            require(isinstance(result[field], str) and result[field], "回执中的命令身份无效")
            binding[key] = result[field]
    role = settled = last_unsettled = None
    for task, requested, responded in tasks:
        step = task.get("execution")
        if step is None:
            continue
        require(isinstance(step, dict), "归槽执行记录无效")
        if "command" in step:
            move = step["command"]
            require(isinstance(move, str) and move and binding.setdefault("move", move) == move,
                    "原搬带命令不一致")
        unload = step.get("unload")
        if unload is None:
            continue
        require(isinstance(unload, dict), "退带记录无效")
        if "command" in unload:
            require(isinstance(unload["command"], str) and unload["command"], "退带命令无效")
        for key in ("volume", "command", "writer_epoch"):
            if key in unload:
                require(binding.setdefault(key, unload[key]) == unload[key], "原卷、退带命令或写入代次不一致")
        bound = "command" in unload and "volume" in unload
        if "writer_epoch" in unload:
            epoch = unload["writer_epoch"]
            require(epoch is None or type(epoch) is int and 2**63 <= epoch < 2**64,
                    "驱动器写入代次无效")
            require((scenario == "B-read") == (epoch is None), "原退带角色与场景不符")
            if bound:
                role = "reader" if epoch is None else "writer"
        if "settled" in unload:
            state = unload["settled"]
            require(type(state) is bool and (state or settled is None and step.get("phase") != "moving"),
                    "原退带结清状态回退或搬带早于结清")
            if bound and state and settled is None:
                settled = responded
            if not state:
                last_unsettled = requested
    return role, settled, last_unsettled


def same_address(first, *others):
    return type(first) is int and 0 <= first < 65536 and all(type(v) is int and v == first for v in others)


def check_plan(plan, change, result):
    source, destination = plan.get("source"), plan.get("destination")
    require(plan.get("barcode") == change["barcode"]
            and plan.get("volume", change["volume"]) == change["volume"]
            and same_address(plan.get("home_address"), result["home_address"])
            and isinstance(source, dict) and source.get("kind") == "drive"
            and same_address(source.get("address"), result["from"])
            and isinstance(destination, dict) and destination.get("kind") == "storage"
            and same_address(destination.get("address"), result["to"])
            and destination.get("drive_serial") is None,
            "搬带计划与原卷、驱动器或归位槽不符")
    if "drive_serial" in source:
        require(isinstance(source["drive_serial"], str) and source["drive_serial"].strip(),
                "原计划的驱动器身份无效")
    if "map" in plan:
        elements = plan["map"]
        require(isinstance(elements, dict), "原计划的元素地址表无效")
        for kind, address in (("dt", result["from"]), ("storage", result["to"])):
            base, count = elements.get(kind + "_start"), elements.get(kind + "_count")
            require(type(base) is int and type(count) is int
                    and 0 <= base <= address < base + count <= 65536, "搬带地址超出原计划的元素范围")
        # 库存槽号从 1 起算，不能直接拿它和 MOVE 元素地址比较。
        return result["to"] - elements["storage_start"] + 1


def check_location(tape, kind, slot=None):
    require(tape.get("location_kind", kind) == kind, "库存位置类型与归槽方向不符")
    if "location" not in tape:
        return
    location = tape["location"]
    drive = kind == "drive"
    require(isinstance(location, dict) and location.get("barcode") == tape["barcode"]
            and same_address(location.get("address"), tape["address"])
            and location.get("element_type") == (4 if drive else 2), "库存位置与原卷或元素地址不符")
    home = location.get("home_slot")
    if drive:
        require(home is None, "归槽前原卷不在驱动器")
    else:
        require(type(home) is int and home > 0 and (slot is None or slot == home), "实际槽号与归位槽不符")


def check_present(record, expected, message):
    """兼容未记录可选字段的旧样本，已有字段必须与原任务一致。"""
    require(isinstance(record, dict) and all(record.get(k, v) == v for k, v in expected.items()), message)


def client(events, scenario):
    first, *tasks, last = events
    start = first["response"]["tape"]
    finish = last["response"]["tape"]
    request, = [e["response"]["request"] for e in tasks if e["method"] == "POST"]
    change = request["change"]
    require(change["kind"] == "media-move" and change["destination"] == "homeslot"
            and request["operation"] and change["volume"] and change["barcode"], "缺少原归槽请求")
    scope = {"library": first["response"]["library_serial"], "namespace": first["response"]["namespace"]}
    check_present(request, scope, "原归槽请求与响应的带库或命名空间不符")
    for tape in (start, finish):
        check_present(tape, dict(scope, library_serial=scope["library"], tapeid=change["barcode"]),
                      "库存的带库、命名空间或条码不符")
        if "assignment" in tape:
            check_present(tape["assignment"], dict(scope, volume=change["volume"], barcode=change["barcode"]),
                          "库存归属与原带库、命名空间、卷或条码不符")
    previous = 0
    end = 0
    for event in events:
        response = event["response"]
        require(event["method"] in ("GET", "POST") and
                event["status"] == (202 if event["method"] == "POST" else 200), "请求未成功")
        require(all(response[k] == first["response"][k] for k in ("namespace", "library_serial")),
                "归槽范围不一致")
        elapsed = Decimal(str(event["elapsed_s"]))
        require(elapsed.is_finite() and elapsed >= 0 and event["start_ns"] >= end, "客户端时序错误")
        previous = event["start_ns"]
        end = previous + elapsed * 10**9
    require(first["method"] == last["method"] == "GET", "缺少首尾库存")
    submitted = None
    succeeded = None
    result = None
    observations = []
    plan = None
    for event in tasks:
        at = Decimal(event["start_ns"] - first["start_ns"]) / 10**9
        if event["method"] == "POST":
            submitted = at
        elif submitted is not None:
            suffix = f'/tasks/{request["epoch"]}/{request["operation"]}'
            require(event["url"].endswith(suffix), "轮询任务不一致")
        if submitted is not None:
            task = event["response"]
            require(task["operation"] == request["operation"] and task["request"] == request
                    and task.get("epoch", request["epoch"]) == request["epoch"],
                    "归槽身份不一致")
            require(task["status"] in ("queued", "running", "succeeded"), "归槽未完成")
            step = task.get("execution")
            if isinstance(step, dict) and "plan" in step:
                require(isinstance(step["plan"], dict) and (plan is None or plan == step["plan"]),
                        "原搬带计划无效或已改变")
                plan = step["plan"]
            responded = at + Decimal(str(event["elapsed_s"]))
            observations.append((task, at, responded))
            if succeeded is not None:
                require(task["status"] == "succeeded" and task["result"] == result,
                        "原任务成功后状态或回执变化")
            elif task["status"] == "succeeded":
                succeeded = responded
                result = task["result"]
    require(succeeded is not None, "原任务未完成")
    require(start["barcode"] == finish["barcode"] == change["barcode"] == result["barcode"]
            and start["volume_uuid"] == finish["volume_uuid"] == change["volume"]
            and result.get("volume", change["volume"]) == change["volume"]
            and same_address(start["address"], result["from"]) and result["from"] != result["to"]
            and same_address(finish["address"], result["to"], result["home_address"]), "归位槽或磁带不符")
    slot = check_plan(plan, change, result) if plan is not None else None
    check_location(start, "drive")
    check_location(finish, "homeslot", slot)
    total = Decimal(previous - first["start_ns"]) / 10**9 + elapsed
    role, settled, pending = unload_evidence(observations, scenario, change["volume"], result)
    return ClientWindow(total, submitted, succeeded, result, request["operation"], role, settled, pending)


class Command:
    def __init__(self, row, drive_seq):
        self.drive_seq = drive_seq
        self.node = row["node"]
        self.issuer = (self.node, row.get("task"), row.get("tid"))
        self.raw = bytes.fromhex(row["cdb_hex"])
        self.start = Decimal(row["offset_s"])
        self.duration = Decimal(row["duration_ms"]) / 1000
        self.end = self.start + self.duration
        self.status = row["status"]
        require(self.raw and len(self.raw) == CDB_LENGTHS.get(self.raw[0] >> 5),
                "CDB 长度无效")
        require(self.status == GOOD or (self.raw[0] == 8 and self.status == CHECK),
                "前台命令未确认，需要单独核验")
        if self.raw[0] == 0xa:
            require(self.raw[1] == 0 and int.from_bytes(self.raw[2:5], "big") > 0,
                    "索引写入长度或模式不符")
        require(self.start.is_finite() and self.duration.is_finite()
                and self.duration >= 0, "命令或时间无效")


def maintenance(commands):
    if not commands:
        return None
    attrs = [c for c in commands if c.raw[0] == 0x8d]
    indexes = [c for c in commands if c.raw[0] == 0x0a]
    reads = [c for c in commands if c.raw == VCR]
    listed = [c for c in commands if c.raw == LIST_VCR]
    require(all(c.status == GOOD for c in indexes + attrs + reads), "索引或属性未确认")
    baseline = None
    if indexes:
        barriers = [c for c in commands if c.raw == SYNC and c.status == GOOD
                    and indexes[-1].end <= c.start]
        require(barriers and reads and attrs and
                any(barriers[0].end <= c.start and c.end <= attrs[0].start for c in reads),
                "缺少屏障后 VCR 或属性更新")
        baseline, = [c for c in reads if barriers[0].end <= c.start and c.end <= attrs[0].start]
        require(len(attrs) == 2 and [w.raw[7] for w in attrs] == [0, 1],
                "只支持完整双分区属性更新样本")
    for w in attrs:
        require(len(w.raw) == 16 and w.raw[7] in (0, 1)
                and any(c.raw == VCI[w.raw[7]] and c.status == GOOD and c.start >= w.end
                        for c in commands), "缺少匹配的 VCI 回读")
    locates = [c for c in commands if c.raw[0] == 0x92]
    spaces = [c for c in commands if c.raw == SPACE_EOD]
    return dict(eod_spaces=len(spaces), eod_space_s=float(sum(c.duration for c in spaces)),
                positioning_s=float(sum(c.duration for c in locates + spaces)),
                observed_span_s=float(commands[-1].end - commands[0].start),
                post_barrier_vcr_s=float(baseline.duration) if baseline else None,
                attribute_writes=len(attrs), index_writes=len(indexes),
                vci_window_s=float(attrs[-1].end - attrs[0].start) if attrs else None,
                write_attribute_s=float(sum(c.duration for c in attrs)),
                vcr_s=float(sum(c.duration for c in reads + listed)) if reads or listed else None,
                listed_vcr_reads=len(listed),
                locates=len(locates), locate_s=float(sum(c.duration for c in locates)))


# 已采集的 FC FULL STATUS 和分两次查询的 PR IN。仅排除无走带的查询。
PR_KEYS = bytes.fromhex("5e000000000000040000")
PR_RESERVATION = bytes.fromhex("5e010000000000040000")
JOINT_PR = {FULL_STATUS, PR_KEYS, PR_RESERVATION}
LIST_VCR = bytes.fromhex("8c000000000000000007000002000000")
JOINT_QUERIES = QUERIES | JOINT_PR | {LIST_VCR}


def complete_final_pr(commands):
    """倒序匹配末尾全部连续快照，不能把半份查询当成预留检查。"""
    end = len(commands)
    while end and commands[end-1].raw in JOINT_PR:
        if commands[end-1].raw == FULL_STATUS:
            end -= 1
        elif end >= 2 and [c.raw for c in commands[end-2:end]] == [PR_KEYS, PR_RESERVATION]:
            end -= 2
        else:
            return False
    return end < len(commands)


def check_periodic_commit(lane):
    """不依赖收尾计时，独立核对 DP 提交和两区属性写回。"""
    raw = [c.raw for c in lane]
    records = [c for c in raw if c[0] == 0x0a]
    check_index_writes(records)
    writes = [c for c in raw if c[0] in (0x10, 0x8d)]
    require(writes == [LEADING_MARK, TRAILING_MARK, SYNC, *WRITE_VCI], "周期 DP 提交不完整或有多余写入")
    positions = [POSITION] if len(records) > 1 else []
    actions = raw if positions else [c for c in raw if c != POSITION]
    start = actions.index(LEADING_MARK)
    commit = [LEADING_MARK, *records, TRAILING_MARK, *positions, SYNC, VCR, *WRITE_VCI, *positions, *VCI]
    require(actions[start:start+len(commit)] == commit, "周期 DP 标记、索引、屏障或双分区属性核验顺序不符")
    # 周期下刷可直接查验 EOD。如果另有逐记录回读，须与本次写入对应。
    after = raw.index(VCI[1], raw.index(SYNC)) + 1
    poll = [TEST_READY, *POLL_QUERIES]
    end = len(raw) - len(poll) if raw[-len(poll):] == poll else len(raw)
    opening = None
    if positions:
        prepare = [locate(1), POSITION, POSITION]
        rechecked = [TEST_READY, POSITION, locate(1), POSITION, *prepare]
        require(raw[:start] in ([], prepare, rechecked, poll + rechecked), "周期 DP 写入前的卷尾查位不符")
    if INDEX_READ in raw[after:end]:
        require(raw[after] == VCR, "周期 DP 回读前缺少 VCR")
        at = after + 1
        if not positions and raw[at] == POSITION:
            at += 1
        positioned_dp_statuses(lane[at:end], records)
        opening = raw[at]
    elif positions:
        require(raw[after:end] in ([], [VCR, locate(1), POSITION], [locate(1), POSITION, VCR]),
                "周期 DP 卷尾定位或查位不符")
    return records, opening


@dataclass(frozen=True)
class PeriodicCommit:
    report: Optional[dict]
    writes: Optional[list]
    opening: Optional[bytes] = None


def trailing_capacity_poll(commands, position, admission):
    # poll_tape 对七次查询逐条执行前后 PR，并以独立的 verify_proof 结束。
    # 两次周期样本均在此之前另有六次 FULL STATUS，不能挪用轮询的守护。
    poll = [op for query in (TEST_READY, *POLL_QUERIES)
            for op in (FULL_STATUS, query, FULL_STATUS)] + [FULL_STATUS]
    tail = commands[commands.index(position) + 1:]
    if [c.raw for c in tail] != [FULL_STATUS] * 6 + poll:
        return None
    if commands[-1].drive_seq - commands[0].drive_seq + 1 != len(commands):
        return None
    node, task, tid = commands[0].issuer
    if not (isinstance(node, str) and node.strip() and isinstance(task, str)
            and re.fullmatch(r"ltfsd-drive-[0-9]+", task) and re.fullmatch(r"[1-9][0-9]*", str(tid))
            and all(c.issuer == commands[0].issuer for c in commands + admission)):
        return None
    return tail[6:]


def periodic_timing(commands, admission=None):
    """分别计量双次下刷，只有完整的连续 DP 收尾可用于比较 VCR 顺序。"""
    summary = maintenance(commands)
    if not summary:
        return PeriodicCommit(None, None)
    summary["dp_end"] = None
    lane = [c for c in commands if c.raw not in JOINT_PR]
    raw = [c.raw for c in lane]
    records, opening = check_periodic_commit(lane)
    result = PeriodicCommit(summary, records, opening)
    if raw.count(VCR) != 2:
        return result
    start = raw.index(SYNC)
    leading = start - summary["index_writes"] - 3
    if (leading < 0 or raw[leading] != LEADING_MARK
            or raw[start-2:start+7] != [TRAILING_MARK, POSITION, SYNC, VCR, *WRITE_VCI, POSITION, *VCI]):
        return result
    end = raw[start+7:]
    if end == [VCR, locate(1), POSITION, TEST_READY, *POLL_QUERIES]:
        poll = trailing_capacity_poll(commands, lane[start+9], admission or [])
        if not poll:
            return result
        commands = commands[:-len(poll)]
        summary["trailing_poll"] = dict(commands=len(poll), span_s=float(poll[-1].end - poll[0].start),
                                        command_s=float(sum(c.duration for c in poll)),
                                        gap_s=float(poll[0].start - commands[-1].end))
        end = end[:3]
    if not complete_final_pr(commands):
        return result
    late = end == [locate(1), POSITION, VCR]
    if late or end == [VCR, locate(1), POSITION]:
        seek = lane[start+7 if late else start+8]
        summary["dp_end"] = dict(vcr_after_position=late, locate_s=float(seek.duration),
                                 from_vci_readback_s=float(commands[-1].end - lane[start+6].end))
    return result


def partition_path(commands, initial=None):
    """只记录 LOCATE 的目标分区变化。没有先验带位时从首次定位开始。"""
    path = [] if initial is None else [initial]
    for c in commands:
        if c.raw[0] == 0x92:
            part = locate_partition(c.raw)
            if not path or part != path[-1]:
                path.append(part)
    return path


def writer_route(dp, ip):
    """完整原写驱轨迹从 DP 开始，写前留在 DP，覆盖前到 IP，回读后留在 DP。"""
    path = partition_path(dp + ip, initial=1)
    require(path == [1, 0, 1], "原写驱归槽跨区顺序或次数不符")
    return len(path) - 1


def normalize_vcr_for_window(c):
    # 仅用于核验窗口形状。基准、分组和总数按原始 CDB 分开核对。
    return VCR if c.raw == LIST_VCR else c.raw


# 原归槽复核在 IP 卷尾反向跨过文件标记，不改变分区。
BACK_ONE_FILEMARK = bytes.fromhex("1101ffffff00")
DATA_RECHECK = [locate(1), POSITION, VCR, SPACE_EOD, POSITION]


def locate_partition(raw):
    part = raw[3]
    block = int.from_bytes(raw[4:12], "big")
    require(part in (0, 1) and raw in (locate(part), locate(part, block)),
            "归槽定位目标不明")
    return part


def after_joint_vci(commands):
    """从最后一次属性写完成开始，按 LOCATE 的目标分区统计走带。"""
    path, barriers = [0], []
    crossing = same_partition = space = Decimal(0)
    for c in commands[1:-1]:
        if c.raw == SYNC:
            barriers.append(path[-1])
        elif c.raw == SPACE_EOD:
            require(path[-1] == 1, "同区卷尾复核必须在 DP")
            space += c.duration
        elif c.raw[0] == 0x92:
            part = locate_partition(c.raw)
            if path[-1] != part:
                crossing += c.duration
                path.append(part)
            else:
                same_partition += c.duration
        else:
            require(c.raw in JOINT_QUERIES or c.raw in (INDEX_READ, LABEL_READ)
                    or (path[-1] == 0 and c.raw == BACK_ONE_FILEMARK),
                    "属性更新后有未识别的驱动器动作")
    return dict(path=path, barrier_partitions=barriers, crossing_s=float(crossing),
                same_partition_s=float(same_partition), eod_space_s=float(space),
                until_unload_s=float(commands[-1].start - commands[0].end))


def to_ip_label(commands):
    """单记录 DP 基线实读后，到读完 IP 卷标。仅凭跟踪不能证明卷标可复用。"""
    lane = [c for c in commands if c.raw not in JOINT_PR]
    raw = [c.raw for c in lane]
    dp_label = [locate(1, 2), LABEL_READ]
    ip_label = [locate(0, 2), LABEL_READ, locate(0, 4)]
    if raw.count(ip_label[0]) != 1:
        return None
    ip = raw.index(ip_label[0])
    if raw[ip:ip+3] != ip_label:
        return None
    via_dp = ip >= 2 and raw[ip-2:ip] == dp_label
    start = ip-2 if via_dp else ip
    if start < 3 or raw[start-2:start] != [INDEX_READ, INDEX_READ]:
        return None
    seek = raw[start-3]
    block = int.from_bytes(seek[4:12], "big")
    if block < 5 or seek != locate(1, block) or lane[start-1].status != CHECK:
        return None
    return dict(via_dp_label=via_dp, elapsed_s=float(lane[ip+1].end - lane[start].start),
                dp_locate_s=float(lane[start].duration) if via_dp else None,
                ip_locate_s=float(lane[ip].duration))


def dp_readback(lane, ip_writes, dp_writes, *, both_labels=False):
    """对齐两条路线，从首次前往 DP 到实读索引后 DP EOD 的位置查询结束。"""
    raw = [normalize_vcr_for_window(c) for c in lane]
    ip = [locate(0, 4), POSITION, *([INDEX_READ, POSITION] * (len(ip_writes)+2)), locate(0), POSITION]
    label = [locate(1, 2), LABEL_READ]
    dp = [POSITION, *([INDEX_READ, POSITION] * (len(dp_writes)+2)), locate(1), POSITION, VCR]
    multi = len(ip_writes) > 1 or len(dp_writes) > 1 or has_multi_index_read(lane)
    windows = []

    for start in range(len(ip), len(raw)):
        if raw[start-len(ip)] != ip[0] or raw[start-len(ip):start] != ip:
            continue
        via_label = raw[start:start+len(label)] == label
        index = start + (len(label) if via_label else 0)
        end = index + len(dp)
        if raw[index+1:end+1] != dp:
            continue
        prefix = [locate(0, 2), LABEL_READ] if both_labels else [VCR]
        if multi and ((both_labels and not via_label)
                      or raw[:start-len(ip)] != [POSITION, *VCI, *prefix]
                      or raw[end-2:] not in (LEGACY_DP_EXIT, SG_DP_EXIT, [*DATA_RECHECK, UNLOAD])):
            continue
        block = int.from_bytes(raw[index][4:12], "big")
        if not 4 <= block < 2**32-len(dp_writes)-2 or raw[index] != locate(1, block):
            continue
        # 首尾分别是起止文件标记，CHECK 本身不能证明标记或正文内容。
        try:
            index_read_statuses(lane[start-len(ip)+2:start-2:2], ip_writes)
            index_read_statuses(lane[index+2:end-2:2], dp_writes)
        except AuditError:
            continue
        window = lane[start:end]
        windows.append(dict(via_label=via_label, opening_block=block,
                            to_position_s=float(window[-1].end - window[0].start),
                            locate_s=float(sum(c.duration for c in window if c.raw[0] == 0x92))))
    require(not multi or len(windows) == 1, "缺少唯一完整的多记录双区回读")
    return windows[0] if len(windows) == 1 else None


def dp_exit(lane):
    """从最后一次 DP EOD 定位后的查位结束，计到 UNLOAD 返回，含途中转去 IP 的成本。"""
    raw = [normalize_vcr_for_window(c) for c in lane]
    anchor = [locate(1), POSITION]
    from_ip = [locate(0), POSITION, BACK_ONE_FILEMARK, POSITION,
               BACK_ONE_FILEMARK, POSITION, locate(0, 5), INDEX_READ, INDEX_READ]
    for part, suffix in ((1, LEGACY_DP_EXIT),
                         (1, [*DATA_RECHECK, UNLOAD]), (1, SG_DP_EXIT),
                         (0, [*anchor, *from_ip, UNLOAD])):
        if raw[-len(suffix):] != suffix:
            continue
        if part == 0 and lane[-2].status != CHECK:
            return None
        # 从 DP 最后一次定位后的查位计时，A3 查位后还有一次 VCR。
        seek = suffix.index(SPACE_EOD) if SPACE_EOD in suffix else 0
        position = lane[seek + 1 - len(suffix)]
        return dict(unload_partition=part, until_unloaded_s=float(lane[-1].end - position.end))
    return None


def check_eod_spaces(scenario, dp, ip):
    # 逐一保留查位和 VCR，只有 PR 查询不改变连续的查验次序。
    if scenario == "A3":
        raw = [c.raw for c in ip if c.raw not in JOINT_PR]
        # 旧轨迹也可能从 IP 退带，或只包含 DP 回读。若已开始在 DP 核对原带位，
        # 则必须完成相应序列，不能把丢失 SPACE 后的两次查位计作旧路径。
        end = next((i for i in reversed(range(len(raw))) if raw[i] == locate(1)), None)
        tail = raw[end+1:-1] if end is not None else []
        if SPACE_EOD in raw or (len(tail) > 2 and all(c in (VCR, POSITION) for c in tail)):
            check_dp_exit(raw)
        return
    for commands, target in ((dp, locate(1)), (ip, UNLOAD)):
        raw = [normalize_vcr_for_window(c) for c in commands if c.raw not in JOINT_PR]
        if SPACE_EOD not in raw:
            continue
        require(scenario == "A1" and raw.count(SPACE_EOD) == 1, "同区卷尾复核场景或次数不符")
        start = raw.index(SPACE_EOD) - DATA_RECHECK.index(SPACE_EOD)
        last = start + len(DATA_RECHECK)
        require(start >= 0 and raw[start:last] == DATA_RECHECK and raw[last:last+1] == [target],
                "同区卷尾复核缺少 DP 实际末端、VCR、带位或后续定位与退带")
        if target != UNLOAD:
            require(not any(c[0] in (0x92, 0x11) for c in raw[last+1:]), "封存后重复定位")


def writer_ip_check(scenario, dp):
    """识别原写驱完成 DP 屏障后才实读原 IP 的完整命令序列。"""
    sync = next((i for i, c in enumerate(dp) if c.raw == SYNC), None)
    if sync is None:
        return dp, None, None
    lane = [c for c in dp[sync+1:] if c.raw not in JOINT_PR]
    if not any(c.raw[0] == 0x92 for c in lane):
        return dp, None, None
    raw = [normalize_vcr_for_window(c) for c in lane]
    prefix = [POSITION, VCR, locate(1, 2), LABEL_READ, locate(0, 2), LABEL_READ,
              locate(0, 4), POSITION]
    require(scenario == "A1" and raw[:8] == prefix
            and raw[-3:] == [locate(0), POSITION, VCR], "归槽覆盖前卷标或旧 IP 卷尾核验不完整")
    records = lane[8:-3]
    require(raw[8:-3] == [INDEX_READ, POSITION] * (len(records) // 2),
            "归槽覆盖前旧 IP 读取或查位缺失")
    index_read_statuses(records[::2])
    window = dict(via_dp_label=True, elapsed_s=float(lane[5].end - lane[2].start),
                  dp_locate_s=float(lane[2].duration), ip_locate_s=float(lane[4].duration))
    return dp[:sync+1], window, float(lane[-1].end - lane[6].start)


def check_writer_history(history, head):
    """IncrementalHead 沿前驱指针直接读数据和尾标记，整链读完才复核 EOD。"""
    require(len(history) >= 5 and [c.raw for c in history[-2:]] == [locate(1), POSITION],
            "原增量的历史索引缺少末端定位和查位")
    limit = int.from_bytes(head[4:12], "big")  # 历史尾标记必须在当前起始标记之前。
    i = 0
    while i < len(history)-2:
        seek = history[i].raw
        block = int.from_bytes(seek[4:12], "big")
        i += 1
        first = i
        while i < len(history)-2 and history[i].raw == INDEX_READ:
            i += 1
        require(seek == locate(1, block) and block >= 5 and block + (i-first) <= limit,
                "原增量的前驱位置或读取范围有误")
        index_read_statuses(history[first:i], leading_mark=False)
        limit = block - 1


def check_writer_admission(commands, periodic, initial):
    """仅核对可见的命令。属性值、原会话资格和 FDB 发布由服务端核验。"""
    if initial == LIST_VCR:
        end = periodic and periodic.report and periodic.report["dp_end"]
        require(end and not end["vcr_after_position"], "缺少原周期直接 VCR 基准")
    lane = [c for c in commands if c.raw not in JOINT_PR]
    raw = [c.raw for c in lane]
    poll = [TEST_READY, *POLL_QUERIES]
    start = len(poll) if raw[:len(poll)] == poll else 0
    if raw[start:start+1] == [TEST_READY]:
        start += 1
    require(raw[start:start+3] == [initial, *VCI], "缺少原写驱准入 VCI 复核")
    # 两次同址核对之间，增量重放至少要实读一份前驱，再返回 DP 卷尾。
    first = start + 3
    require(SPACE_EOD in raw and first < len(raw), "缺少封存前 DP 核验")
    size = 2 + (len(periodic.writes)+2)*2 + 2
    last = raw.index(SPACE_EOD) - 1 - size
    require(last >= first + size and raw[first] == raw[last], "缺少同址原增量实读")
    if periodic.opening is not None:
        require(raw[first] == periodic.opening, "A1 与周期实读的 DP 增量起点不一致")
    statuses = []
    for pos in (first, last):
        stop = pos + size - 2
        require(raw[stop:stop+2] == [locate(1), POSITION], "原增量末端查位不完整")
        statuses.append(positioned_dp_statuses(lane[pos:stop], periodic.writes))
    require(statuses[0] == statuses[1], "原增量复读状态不一致")
    check_writer_history(lane[first+size:last], raw[first])


def check_ip_only(commands, periodic):
    """A2 的 IP 覆盖不得夹带 DP 重写或多余的文件标记。"""
    lane = [c for c in commands if c.raw not in JOINT_PR]
    raw = [c.raw for c in lane]
    writes = [index_record(c) for c in raw if c[0] == 0x0a]
    commit = [locate(0, 4), LEADING_MARK, *writes, TRAILING_MARK, SYNC, VCR]
    pair = [WRITE_VCI[0], VCI[0], WRITE_VCI[1], VCI[1]]
    if len(writes) == 1 and raw == commit + pair + [UNLOAD]:
        return
    # 历史固定分页归槽在 IP 覆盖前另有一次 DP 屏障、旧 IP 实读及同址定位。
    admission = [TEST_READY, MODE_DEVICE, VCR, VCR, *VCI]
    start = len(admission)
    require(raw[:start] == admission, "A2 的 IP 覆盖或归槽准入核验不完整")
    label_first = raw[start:start+2] == [locate(1, 2), LABEL_READ]
    if label_first:
        marker = start + 2
        require(marker < len(raw) and raw[marker][:4] == locate(1, 4)[:4],
                "A2 读取卷标后缺少 DP Full 定位")
        lane = lane[:start] + lane[marker:]
    opening = next((c for c in lane[start:] if c.raw != POSITION), None)
    require(opening is not None, "A2 缺少首次 DP 核验")
    first, _ = checked_dp_window(lane, opening)
    seek = next((c.raw for c in lane[start:] if c.raw[:4] == locate(1, 4)[:4]), None)
    require(seek is not None, "A2 缺少本代 DP Full 定位")
    if periodic and periodic.opening is not None:
        require(seek == periodic.opening, "A2 与周期实读的 DP Full 起点不一致")
    block = int.from_bytes(seek[4:12], "big")
    require(4 <= block <= 2**32-4, "A2 的 DP Full 起点不合法")
    phase = commands[commands.index(first):]
    fixed_home_moves(phase, block, opening.raw == INDEX_READ, label_first=label_first,
                     dp_writes=periodic.writes if periodic else None)


def joint_timing(scenario, dp, ip, periodic, *, initial, uninterrupted, same_dp):
    """各分区从首次索引 WRITE 开始计到零计数屏障返回。"""
    def commit(commands, target, prepare, trailer):
        if target == locate(1):
            # 原归槽请求可与空闲轮询相邻。只识别完整前缀，保留端到端耗时。
            poll = (TEST_READY, *POLL_QUERIES)
            commands = [c for c in commands if c.raw != FULL_STATUS]
            if tuple(c.raw for c in commands[:len(poll)]) == poll:
                commands = commands[len(poll):]
        actions = [c for c in commands if c.raw not in JOINT_QUERIES]
        writes = [c.raw for c in actions if c.raw[0] == 0x0a]
        check_index_writes(writes)
        size = len(writes) + 4
        if target == locate(1):
            # A1 先核对原 DP/IP，非分页计划封存前后也可分别定位 DP 卷尾。
            for c in actions[:-size]:
                if c.raw[0] == 0x92:
                    locate_partition(c.raw)
                else:
                    require(c.raw in (LABEL_READ, INDEX_READ, SPACE_EOD), "联合提交准备期间有非预期动作")
            actions = actions[-size:]
        require([c.raw for c in actions] == [target, LEADING_MARK, *writes, TRAILING_MARK, SYNC],
                "联合提交的索引动作顺序异常")
        if multi:
            # 以定位和下一阶段为界。旧 IP 实读前的查位由 writer_ip_check 核对。
            start = commands.index(actions[0])
            raw = [c.raw for c in commands[start:] if c.raw not in JOINT_PR]
            expected = [target, *prepare, LEADING_MARK, *writes, TRAILING_MARK, POSITION, SYNC, *trailer]
            require(raw == expected, "多记录联合提交的带位、标记或屏障顺序异常")
        return actions[2], actions[-1], writes

    # 通用恢复核验可能在写完属性后补发屏障，不计入首次提交。
    require(ip[0].raw == locate(0, 4), "IP 阶段没有从定位 IP 起始标记开始")
    attrs = [i for i, c in enumerate(ip) if c.raw[0] == 0x8d]
    require(tuple(ip[i].raw for i in attrs) == WRITE_VCI, "联合提交的属性命令不匹配")
    first, last = attrs
    multi = any(sum(c.raw[0] == 0x0a for c in commands) > 1 for commands in (dp, ip))
    allowed = JOINT_PR if multi else JOINT_QUERIES
    require(all(c.raw in allowed for c in ip[first+1:last]), "两次属性写之间存在额外动作")
    original = dp
    dp, labels, old_ip_check = writer_ip_check(scenario, dp)
    crossings = writer_route(original, ip) if labels else None
    lane = [c for c in ip[last+1:] if c.raw not in JOINT_PR]
    check_eod_spaces(scenario, dp, ip)
    # 两种写入顺序整体匹配。IP 先核对模式时，DP 写前查位两次，IP 屏障后直接读取 VCR。
    mode = next((c.raw for c in ip[1:first] if c.raw not in JOINT_PR), None) == MODE_DEVICE
    dp_prepare = [POSITION, POSITION] if mode else [POSITION]
    ip_prepare = [MODE_DEVICE, POSITION] if mode else [POSITION]
    dp_write, dp_barrier, dp_writes = commit(dp, locate(1), dp_prepare, [] if labels else [POSITION])
    ip_write, ip_barrier, ip_writes = commit(ip[:first], locate(0, 4), ip_prepare, [VCR] if mode else [POSITION, VCR])
    readback = dp_readback(lane, ip_writes, dp_writes, both_labels=mode and scenario == "A3")
    rechecks = None
    samples = [c for c in original + ip if c.raw in (VCR, LIST_VCR)]
    listed = any(c.raw == LIST_VCR for c in samples)
    if labels or listed:
        recheck = LIST_VCR if listed else VCR
        sequence = [c.raw for c in original + ip if c.raw in (VCR, LIST_VCR, SYNC, SPACE_EOD)]
        after = [c.raw for c in ip[first:] if c.raw not in JOINT_PR]
        if initial == LIST_VCR:
            require(scenario == "A1", "列表准入仅适用 A1 原写驱")
            require(uninterrupted, "周期 DP 后有其他前台命令，不能借用原周期直接 VCR 基准")
        if labels:
            require(same_dp, "周期 DP 后有装卸或写入，无法核对原写驱的增量准入")
        if initial == LIST_VCR or (labels and periodic.writes):
            check_writer_admission(original, periodic, initial)
        complete = (labels and readback and
                    sequence == [initial, recheck, SPACE_EOD, SYNC, VCR, recheck,
                                 SYNC, VCR, VCR, recheck, SPACE_EOD] and
                    after[:7] == [*WRITE_VCI, POSITION, *VCI, VCR, locate(0, 4)])
        if listed:
            require(complete, "原写驱缺少 VCR 基准、VCI 双份回读、列表复核或新双区实读")
        if complete:
            rechecks = dict(before_seal=float(samples[1].duration), before_ip=float(samples[3].duration),
                            after_pair=float(samples[6].duration))
            if initial == LIST_VCR:
                rechecks["admission"] = float(samples[0].duration)
    return dict(writer_crossings=crossings, vcr_recheck_s=rechecks,
                dp_write_to_barrier_s=float(dp_barrier.end - dp_write.start),
                between_s=float(ip_write.start - dp_barrier.end),
                ip_write_to_barrier_s=float(ip_barrier.end - ip_write.start),
                to_ip_label=labels or (to_ip_label(dp) if scenario == "A1" else None),
                old_ip_check_s=old_ip_check,
                dp_readback=readback,
                dp_exit=dp_exit(lane),
                after_vci=after_joint_vci(ip[last:]))


TOLERANCE = Decimal(".00001")


def is_drive_probe(row):
    return (row["source"] == "bg" and row["status"] == GOOD
            and bytes.fromhex(row["cdb_hex"]) in DRIVE_INQUIRIES)


def changes_dp(row):
    """只有装卸、写记录或非零文件标记可以切断与周期 DP 的关联。"""
    raw = bytes.fromhex(row["cdb_hex"])
    require(row["source"] == "fg" and raw and len(raw) == CDB_LENGTHS.get(raw[0] >> 5),
            "周期 DP 与归槽之间的驱动器命令无效")
    if raw in (LOAD, UNLOAD) or (raw[0] in (0x0a, 0x10) and any(raw[2:5])):
        require(row["status"] == GOOD, "周期 DP 之后的装卸或写入未确认")
        return True
    return False


def return_rows(rows, start, capture, joint, return_only_end):
    """在过滤探测和早期阶段之前检查原始顺序及归槽边界。"""
    previous = None
    phase = None
    first = "forced_dp" if joint else "ip"
    transitions = {None: first, "forced_dp": "ip", "ip": "unload"}
    if capture is not None:
        stages = capture["stages"]
        ip = start + Decimal(str(stages["forced_dp"]["s"])) if joint else start
        unload = ip + Decimal(str(stages["ip"]["s"])) if "ip" in stages else ip
        if not joint and "ip" not in stages:
            unload = Decimal(str(stages["all"]["s"])) - Decimal(str(stages["unload"]["s"]))
        boundaries = {"ip": ip, "unload": unload}
        require(start.is_finite() and ip.is_finite() and unload.is_finite()
                and 0 <= start <= ip <= unload and (not joint or start < ip < unload),
                "归槽阶段时间无效")
    for row in rows:
        at = Decimal(row["offset_s"])
        require(at.is_finite() and (previous is None or at >= previous), "归槽命令时间倒退或无效")
        if return_only_end is not None:
            require(0 <= at < return_only_end, "命令发起时间超出归槽采集窗口")
        previous = at
        stage = row["phase"]
        if phase is None and stage not in ("forced_dp", "ip", "unload"):
            if start is None:
                require(stage in ("firstdp", "dp"), "缺少区分前台请求与归槽的时间轴")
            else:
                require(at < start + TOLERANCE, "归槽期间混入先前阶段")
            if start is not None and row["device"] == "TD8":
                duration = Decimal(row["duration_ms"]) / 1000
                require(duration.is_finite() and duration >= 0
                        and (at + duration <= start + TOLERANCE or is_drive_probe(row)),
                        "前一阶段驱动器命令跨入归槽")
            yield row
            continue
        if stage != phase:
            require(stage == transitions.get(phase)
                    or (not joint and phase is None and stage == "unload"), "归槽阶段顺序不符")
            phase = stage
            if phase == first:
                require(start is None or at >= start - TOLERANCE, "归槽命令早于客户端请求")
            else:
                expected = locate(0, 4) if phase == "ip" else UNLOAD
                require(row["device"] == "TD8" and row["source"] == "fg"
                        and bytes.fromhex(row["cdb_hex"]) == expected, "归槽阶段首命令不符")
                require(capture is None or abs(at - boundaries[phase]) <= TOLERANCE,
                        "强制 DP 或 IP 阶段与设备动作时间不符")
        if row["source"] == "bg" and row["device"] == "TD8":
            require(is_drive_probe(row), "归槽期间驱动器探测异常")
        yield row


def return_window(events, capture, total, joint):
    """以客户端纳秒时间计时，兼容仅采集归槽时双精度秒相减的舍入。"""
    stages = capture["stages"]
    span = stages["all"]["s"]
    end_offset = Decimal(str(span))
    start = end_offset - total
    if start < 0:
        begin = events[0]["start_ns"] / 1e9
        end = events[-1]["start_ns"] / 1e9 + events[-1]["elapsed_s"]
        require(capture.get("begin") == begin and capture.get("end") == end
                and span == capture["return"] == end - begin
                and -start <= Decimal.from_float(ulp(end)), "归槽阶段时间无效")
        phases = ("forced_dp", "ip", "unload") if joint else ("ip", "unload")
        require(stages.keys() <= {"all", *phases}, "仅采集归槽时不能包含其他阶段")
        if "ip" in stages:
            require(sum(stages[p]["s"] for p in phases if p in stages) == span,
                    "归槽阶段时长之和与采集窗口不符")
        return Decimal(0), end_offset
    return start, None


def measure(scenario, events, rows, capture=None):
    window = client(events, scenario)
    total, result = window.total, window.result
    drive, moves, first_periodic, periodic, forced_dp = [], [], [], [], []
    counts = Counter()
    return_commands = {}
    drive_seq = 0
    uninterrupted = same_dp = True
    start = return_only_end = None
    joint = scenario in ("A1", "A3")
    if capture is not None:
        start, return_only_end = return_window(events, capture, total, joint)
        for event in events[2:-1]:
            require(event["start_ns"] >= 0, "时间戳无效")
        for a, b in zip(events, events[1:]):
            require((b["start_ns"] - a["start_ns"]) / 1e9 - a["elapsed_s"] < 3,
                    "历史采集客户端间隔异常或丢失轮询")
    for row in return_rows(rows, start, capture, joint, return_only_end):
        counts[row["phase"]] += 1
        require(row["source"] in ("fg", "bg"), "命令来源未知")
        # 在筛选阶段前为所有 TD8 前台命令编号，以识别周期内穿插的其他请求。
        if row["device"] == "TD8" and row["source"] == "fg":
            drive_seq += 1
        if (scenario in ("A1", "A2") and periodic and not drive and row["device"] == "TD8"
                and row["phase"] not in ("dp", "forced_dp" if joint else "ip") and not is_drive_probe(row)):
            # 前台命令阻止列表准入借用会话 VCR。只读 GET 即使改变带位，
            # 也不改变 A1 原增量或 A2 同代 Full 的起点和记录边界。
            uninterrupted = False
            if changes_dp(row):
                same_dp = False
        if row["phase"] not in ("firstdp", "dp", "forced_dp", "ip", "unload"):
            continue
        if row["phase"] in ("forced_dp", "ip", "unload"):
            return_commands.setdefault(row["device"], {"fg": 0, "bg": 0})[row["source"]] += 1
        if row["source"] == "bg":
            probe = bytes.fromhex(row["cdb_hex"])
            require(len(probe) == 6 and probe[0] == 0x12, "后台有非探测命令")
            continue
        command = Command(row, drive_seq)
        if command.raw == LIST_VCR:
            require(scenario == "A1" and row["device"] == "TD8" and row["phase"] in ("forced_dp", "ip"),
                    "VCR 列表复核阶段不符")
        if command.raw == SPACE_EOD:
            require(row["device"] == "TD8" and (
                    scenario == "A1" and row["phase"] in ("forced_dp", "ip")
                    or scenario in ("A2", "A3") and row["phase"] == "ip"), "同区卷尾复核阶段不符")
        if row["device"] == "robot":
            if command.raw[0] == 0xa5:
                moves.append(command)
        elif row["device"] != "TD8":
            raise AuditError("存在未归属的前台设备命令")
        elif row["phase"] == "firstdp":
            first_periodic.append(command)
        elif row["phase"] == "dp":
            periodic.append(command)
        else:
            if row["phase"] == "forced_dp":
                forced_dp.append(command)
            else:
                require(row["phase"] == ("unload" if command.raw == UNLOAD else "ip"),
                        "IP 与退带阶段不符")
            drive.append(command)
    move, = moves
    unload, = [c for c in drive if c.raw == UNLOAD]
    client_to_drive = move_to_client = None
    require(unload.status == move.status == GOOD and len(move.raw) == 12
            and int.from_bytes(move.raw[4:6], "big") == result["from"]
            and int.from_bytes(move.raw[6:8], "big") == result["to"], "搬带命令不匹配")
    if capture is not None:
        stamps = capture["clock"]
        require(len(stamps) == 3 and all(abs(us) < 1000 for us in stamps)
                and abs(Decimal(str(capture["return"])) - total) < Decimal(".00001"),
                "时钟漂移或客户端时间不匹配")
        stages = capture["stages"]
        require(set(counts).issubset(set(stages) - {"all"}), "采集阶段缺失")
        require(sum(counts.values()) == stages["all"]["total"] and all(
            counts[k] == v["total"] for k, v in stages.items() if k != "all"),
            "跟踪截断或阶段记录不一致")
        submitted = start + window.submitted
        require(all(c.start >= submitted - TOLERANCE for c in drive if c.raw[0] in (0x0a, 0x10, 0x8d)),
                "强制索引写入、文件标记或属性写入早于原归槽请求")
        require(submitted - TOLERANCE <= unload.start
                and move.end <= start + window.succeeded + TOLERANCE
                and drive[0].start >= start - TOLERANCE, "退带或搬带超出原请求至首次成功响应窗口")
        require(window.first_settled is None or unload.end <= start + window.first_settled + TOLERANCE,
                "原退带结清响应早于设备完成")
        # 轮询可能跨越 MOVE，只能用请求起点排除搬带后仍未结清的记录。
        require(window.last_unsettled_request is None
                or start + window.last_unsettled_request <= move.start + TOLERANCE,
                "搬带开始后的查询仍显示原退带未结清")
        require(abs(Decimal(str(stages["unload"]["s"])) - (start + total - unload.start))
                <= TOLERANCE, "退带样本窗口错误")
        client_to_drive = float(max(0, drive[0].start - start))
        move_to_client = float(max(0, start + total - move.end))
    require((move.node == unload.node or capture is not None)
            and all(c.node == unload.node for c in drive) and drive[-1] is unload
            and all(a.end <= b.start for a, b in zip(drive, drive[1:]))
            and unload.end <= move.start and move.end - drive[0].start <= total
            and move.end - unload.start <= window.succeeded - window.submitted + TOLERANCE,
            "设备时序或时钟域不匹配")
    prior = first_periodic + periodic
    require(not prior or (prior[-1].end <= drive[0].start and
            (start is None or prior[-1].end <= start + TOLERANCE) and
            all(a.end <= b.start for a, b in zip(prior, prior[1:])) and
            all(c.node == unload.node for c in prior)), "周期维护与归槽重叠或跨时钟域")
    initial = next((c.raw for c in drive if c.raw in (VCR, LIST_VCR)), VCR)
    admission = drive if initial == LIST_VCR else None
    periodic_report = periodic_timing(periodic, admission)
    forced = maintenance(drive)
    if scenario in ("B-read", "B-write"):
        for c in drive[:-1]:
            if c.raw[0] == 0x92:
                locate_partition(c.raw)
            else:
                require(c.raw in JOINT_QUERIES or c.raw in (LABEL_READ, INDEX_READ, BACK_ONE_FILEMARK),
                        "无欠账场景包含写入或未识别的驱动器动作")
    else:
        require(scenario in ("A1", "A2", "A3") and forced["index_writes"]
                and bool(forced_dp) == (scenario != "A2"), "场景与强制维护不一致")
        if forced_dp:
            require(drive[:len(forced_dp)] == forced_dp, "联合提交的 DP 命令不连续")
            ip = drive[len(forced_dp):]
            forced["joint"] = joint_timing(scenario, forced_dp, ip, periodic_report, initial=initial,
                                           uninterrupted=uninterrupted, same_dp=same_dp)
        else:
            check_ip_only(drive, periodic_report if same_dp else None)
    forced["final_dp_eod_recheck"] = any(c.raw == SPACE_EOD for c in drive[len(forced_dp):])
    forced["observed_partition_changes"] = max(0, len(partition_path(drive)) - 1)
    return dict(scenario=scenario, operation=window.operation, scenario_source="operator",
                return_commands=return_commands, cpu_s=None, fdb_s=None,
                unload_role=window.unload_role, unload_settled=True if window.first_settled is not None else None,
                capture=capture.get("arm") if capture else None, client_s=float(total), unload_s=float(unload.duration),
                wait_move_s=float(move.start - unload.end), move_s=float(move.duration),
                before_unload_s=float(unload.start - drive[0].start),
                client_to_drive_s=client_to_drive, move_to_client_s=move_to_client,
                client_edges_s=float(total - (move.end - drive[0].start)),
                authorization=False, first_periodic=periodic_timing(first_periodic).report,
                periodic=periodic_report.report, forced=forced)


def main():
    parser = AuditParser(description=__doc__)
    parser.add_argument("scenario", choices=["A1", "A2", "A3", "B-read", "B-write"], help="原归槽任务场景")
    parser.add_argument("events", type=Path, metavar="批次.move.events", help="客户端首尾库存、请求和轮询记录")
    parser.add_argument("commands", type=Path, metavar="批次.csv", help="设备命令表，同目录还需同批次 JSON")
    args = parser.parse_args()
    try:
        events = json_lines(args.events, 16 << 20)
        stem = args.commands.stem
        require(args.events.name == stem + ".move.events", "任务文件名称不匹配")
        with local_file(args.commands.with_suffix(".json"), 16 << 20).open() as stream:
            capture = json.load(stream)
        require(capture["arm"] == stem, "命令与样本不对应")
        with local_file(args.commands, 64 << 20).open() as stream:
            output = measure(args.scenario, events, csv.DictReader(stream), capture)
        print(json.dumps(output, ensure_ascii=False, allow_nan=False))
    except (ArithmeticError, OSError, KeyError, ValueError, TypeError, IndexError, AttributeError, csv.Error) as error:
        parser.exit(2, f"归槽样本无效，{diagnostic(error)}\n")


if __name__ == "__main__":
    main()
