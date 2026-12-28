"""离线统计单驱、单方向、整记录长流的定位后速率。只处理独占驱动器的完整 ftrace。
需用已校验的正文长度交叉检查，并确认同长度索引等非正文命令不会被计入。
跟踪本身不能证明摘要、缓存状态或 FDB 发布成功。
"""
import argparse
import json
import math
from pathlib import Path
import re

EVENT = re.compile(
    r"(\d+\.\d+): scsi_dispatch_cmd_(start|done): host_no=(\d+) channel=(\d+) "
    r"id=(\d+) lun=(\d+) .*?raw=([0-9a-fA-F ]+)\)"
)

RESULT = re.compile(
    r"result=\(driver=(\S+) host=(\S+) message=(\S+) status=([^\s)]+)\)"
)
CDB_LENGTHS = {0: 6, 1: 10, 2: 10, 4: 16, 5: 12}


def completed(lines, address, timestamp=float):
    """同一驱动器内按下发和完成配对。缺事件或并发无法区分时拒绝计算。"""
    pending = None
    previous = None
    for line in lines:
        if "LOST " in line and "EVENTS" in line:
            raise ValueError("跟踪丢失事件")
        if "scsi_dispatch_cmd_" not in line:
            continue
        match = EVENT.search(line)
        if not match:
            raise ValueError("不支持的 SCSI 跟踪格式或未完成命令")
        ts, phase, host, channel, target, lun, raw = match.groups()
        if ":".join((host, channel, target, lun)) != address:
            continue
        cdb = bytes.fromhex(raw)
        if not cdb or CDB_LENGTHS.get(cdb[0] >> 5) != len(cdb):
            raise ValueError("缺少完整的标准 CDB 或命令长度不支持")
        ts = timestamp(ts)
        if previous is not None and ts < previous:
            raise ValueError("同驱时间倒退")
        previous = ts
        if phase == "start":
            if pending is not None:
                raise ValueError("同驱并发或缺少完成记录")
            pending = (cdb, ts)
        else:
            if pending is None or pending[0] != cdb or pending[1] > ts:
                raise ValueError("无法配对命令")
            result = RESULT.search(line, match.end())
            if result is None:
                raise ValueError("缺少完整的命令完成状态")
            ok = result.groups() == ("DRIVER_OK", "DID_OK", "COMMAND_COMPLETE", "SAM_STAT_GOOD")
            yield cdb, pending[1], ts, ok
            pending = None
    if pending is not None:
        raise ValueError("跟踪截断")


def measure(lines, address, direction, record_bytes, expected_bytes, native, file_bytes=None):
    if (direction not in ("write", "read") or not math.isfinite(native)
            or min(record_bytes, expected_bytes, native) <= 0):
        raise ValueError("需要有效的读写方向、块长、正文长度和标称 MB/s")
    if expected_bytes % record_bytes:
        raise ValueError("只支持整记录对照，不能从请求长度推断末尾短记录")
    if file_bytes is not None and (sum(file_bytes) != expected_bytes or any(
            length <= 0 or length % record_bytes for length in file_bytes)):
        raise ValueError("逐文件长度须为整记录且合计等于已核验正文长度")
    files = []
    boundary = 0
    gap_commands = {}
    position = setup_position = first = last = barrier = None
    total = calls = 0
    body_time = barrier_time = 0.0
    max_command = max_gap = -1.0
    gap_before = slow_number = slow_offset = None
    setup_locates = body_locates = 0
    setup_locate_s = body_locate_s = 0.0
    filemarks = barriers = mam_calls = 0
    mam_time = 0.0
    pr_time = 0.0
    pr_calls = 0
    pr_between = pr_between_calls = None
    opcode = 0x0A if direction == "write" else 0x08
    for cdb, start, end, ok in completed(lines, address):
        if not ok:
            if total == expected_bytes and (direction == "read" or barrier is not None):
                continue
            if first is not None or (cdb[0] == opcode and (
                    cdb[1] == 1 or int.from_bytes(cdb[2:5], "big") == record_bytes)):
                raise ValueError("测量期间命令失败，不能确认实际传输量")
            position = setup_position = None
            continue
        if cdb[0] == 0x1B and first is not None and (
                total < expected_bytes or (direction == "write" and barrier is None)):
            raise ValueError("正文或持久化屏障完成前装卸介质，不能确认同卷传输")
        if cdb[0] == 0x92:
            if first is None:
                setup_locates += 1
                setup_locate_s += end - start
            elif total < expected_bytes or (direction == "write" and barrier is None):
                body_locates += 1
                body_locate_s += end - start
        if first is None:
            if cdb[0] == 0x55 and direction == "write":  # MODE SELECT(10)
                setup_position = position
            elif cdb[0] in (0x92, 0x34):  # LOCATE(16) 或 READ POSITION
                if cdb[0] == 0x92:
                    setup_position = None
                # IMMED LOCATE 返回时机械移动可能尚未结束。
                position = None if cdb[0] == 0x92 and cdb[1] & 1 else end
            elif cdb[0] in (0x01, 0x08, 0x0a, 0x10, 0x11, 0x1b, 0x2b) and cdb[0] != opcode:
                position = setup_position = None
        if first is not None and cdb[0] == 0x5E:
            pr_time += end - start
            pr_calls += 1
        # Count from the first body WRITE through the barrier covering the
        # final byte. A later checkpoint is outside this measurement.
        if direction == "write" and first is not None and (total < expected_bytes or barrier is None):
            if cdb == bytes.fromhex("10 00 00 00 00 00"):
                barriers += 1
                barrier_time += end - start
                if barrier is None:
                    barrier = end
            elif cdb[0] == 0x10 and int.from_bytes(cdb[2:5], "big"):
                filemarks += 1
            elif cdb[0] in (0x8C, 0x8D):
                mam_calls += 1
                mam_time += end - start
        # 不计入正文的变长传输（例如索引）仍占用两文件间的设备时间。
        count = int.from_bytes(cdb[2:5], "big") if cdb[0] == opcode else None
        if count is None or (cdb[1] == 0 and count not in (0, record_bytes)):
            if count is not None and first is None:
                position = setup_position = None
            if file_bytes is not None and last is not None and total == boundary:
                item = gap_commands.setdefault(f"{cdb[0]:02x}", dict(calls=0, seconds=0.0))
                item["calls"] += 1
                item["seconds"] += end - start
            continue
        if count == 0:
            raise ValueError("零长度传输无法作为正文记录")
        if cdb[1] == 1:
            if first is None and setup_position is not None:
                # 切换到固定块后的带位复核不能吞掉模式切换时间。
                position = setup_position
            count *= record_bytes
        elif cdb[1] != 0:
            raise ValueError("不支持的记录传输标志")
        if position is None or start < position:
            raise ValueError("缺少正文定位完成时间")
        if first is None:
            first = start
        if last is not None and start < last:
            raise ValueError("同一驱动器正文时间倒退")
        if file_bytes is not None:
            if total == boundary:
                if len(files) >= len(file_bytes):
                    raise ValueError("跟踪超过逐文件长度")
                size = file_bytes[len(files)]
                boundary += size
                file_start = start
                device_s = sum(item["seconds"] for item in gap_commands.values())
                unassigned = None if last is None else max(0.0, start - last - device_s)
                files.append(dict(payload_bytes=size, first_command=calls + 1, commands=0,
                                  preceding_gap_s=None if last is None else start - last,
                                  preceding_gap_commands=gap_commands,
                                  preceding_gap_unattributed_s=unassigned,
                                  max_command_s=-1.0, offset=total))
                gap_commands = {}
            if total + count > boundary:
                raise ValueError("正文命令跨越指定文件边界")
            current = files[-1]
            current["commands"] += 1
            current["span_s"] = end - file_start
            if end - start > current["max_command_s"]:
                current.update(max_command_s=end - start, max_command_number=calls + 1,
                               max_command_offset=total - current["offset"])
        if end - start > max_command:
            max_command, slow_number, slow_offset = end - start, calls + 1, total
        if last is not None and start - last > max_gap:
            max_gap, gap_before = start - last, calls + 1
        body_time += end - start
        if pr_calls:
            pr_between = pr_time
            pr_between_calls = pr_calls
        total += count
        calls += 1
        last = end
        barrier = None
    if total != expected_bytes:
        raise ValueError(f"正文与预期不符，跟踪 {total}，预期 {expected_bytes}")
    finish = barrier if direction == "write" else last
    if finish is None or finish <= position:
        raise ValueError("缺少末次写入后的持久化屏障或有效计时")
    elapsed = finish - position
    speed = total / elapsed / 1_000_000
    budget = total / native / 1_000_000
    result = dict(direction=direction, payload_bytes=total, commands=calls,
                native_budget_s=budget, mean_budget_ms_per_command=budget * 1000 / calls,
                excess_s=max(0.0, elapsed - budget),
                elapsed_s=elapsed, initial_wait_s=first - position, command_span_s=last - first,
                body_commands_s=body_time, between_commands_s=last - first - body_time,
                pr_between_s=pr_between, pr_between_calls=pr_between_calls,
                drain_s=finish - last, body_MB_s=speed, native_MB_s=native,
                max_command_s=max_command, max_command_number=slow_number,
                max_command_offset=slow_offset, max_gap_s=max(0.0, max_gap),
                max_gap_before_command=gap_before, setup_locate_calls=setup_locates,
                setup_locate_s=setup_locate_s, body_locate_calls=body_locates,
                body_locate_s=body_locate_s, native_percent=100 * speed / native)
    if files:
        result["files"] = files
    if direction == "write":
        result.update(filemark_calls=filemarks, barrier_calls=barriers, barrier_s=barrier_time,
                      mam_calls=mam_calls, mam_s=mam_time)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path, help="scsi_dispatch_cmd_start/done 跟踪文件")
    parser.add_argument("direction", choices=["read", "write"])
    parser.add_argument("--address", required=True, help="驱动器的 host:channel:id:lun")
    parser.add_argument("--record-bytes", required=True, type=int, help="每条磁带记录的字节数")
    parser.add_argument("--expected-bytes", required=True, type=int, help="已核验正文总字节数")
    parser.add_argument("--native-mb-s", required=True, type=float, help="该驱动器与介质组合的原生 MB/s")
    parser.add_argument("--file-bytes", nargs="+", type=int,
                        help="按实际传输顺序给出每个文件的已核验字节数")
    args = parser.parse_args()
    try:
        with args.trace.open() as stream:
            result = measure(stream, args.address, args.direction, args.record_bytes,
                             args.expected_bytes, args.native_mb_s, args.file_bytes)
        print(json.dumps(result, allow_nan=False))
    except (OSError, ValueError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
