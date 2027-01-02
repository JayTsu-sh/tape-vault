"""按受管归槽原任务验证离线时间报告。"""
import csv
import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

import tape_return_report as report
import tape_unload_audit as audit
from tape_unload_audit import (
    GOOD, UNLOAD, VCR, VCI, SYNC, locate, WRITE_VCI, LEADING_MARK, TRAILING_MARK,
    FULL_STATUS, TEST_READY, POLL_QUERIES, POSITION, INDEX_READ, CHECK, MODE_DEVICE,
)


def events():
    request = dict(epoch=1, operation="op", change=dict(kind="media-move", destination="homeslot",
                                              barcode="vol", volume="v"))
    task = dict(operation="op", request=request, status="queued")
    result = {"from": 1, "to": 1007, "barcode": "vol", "home_address": 1007}
    def event(i, response, method='GET'):
        return dict(url="/tasks/1/op", method=method, status=202 if method=='POST' else 200,
                    elapsed_s=0.25, start_ns=i * 10**9,
                    response=dict(response, library_serial="library", namespace="ns"))
    return [event(0, dict(tape=dict(barcode="vol", address=1, volume_uuid="v"))),
            event(1, task, 'POST'), event(3, task),event(5, task),event(7, task),event(9, dict(task,status="succeeded",result=result)),
            event(10,dict(tape=dict(barcode="vol", address=1007,volume_uuid="v")))]


def cmd(at, cdb, phase="unload", device="TD8", ms="500"):
    return dict(node="one", device=device, source="fg", cdb_hex=cdb.hex(), status=GOOD,
                offset_s=str(at), duration_ms=ms, phase=phase)


def tail():
    return [cmd(6, UNLOAD), cmd(8, bytes.fromhex("a5000000000103ef00000000"),device="robot")]


def periodic_commit():
    raw = [LEADING_MARK, bytes.fromhex("0a0000004000"), TRAILING_MARK, SYNC, VCR, *WRITE_VCI, *VCI]
    return [cmd(-10+i, c, "dp") for i, c in enumerate(raw)]


def polled_unload(writer_epoch=None):
    trace = events()
    for event, phase in zip(trace[2:5], ("unloading", "unloading", "moving")):
        unload = dict(volume="v", command="original-unload", writer_epoch=writer_epoch,
                      settled=phase == "moving")
        step = dict(phase=phase, unload=unload)
        if phase == "moving":
            step["command"] = "original-move"
        event["response"].update(status="running", execution=step)
    return trace


def planned_return():
    trace = polled_unload()
    trace[2]["response"]["execution"]["plan"] = dict(
        barcode="vol", home_address=1007, source=dict(kind="drive", address=1, drive_serial="disk"),
        destination=dict(kind="storage", address=1007, drive_serial=None),
        map=dict(storage_start=1001, storage_count=8, dt_start=1, dt_count=2))
    return trace


def full_pair():
    dp = [cmd(-.5, locate(1), "forced_dp", ms="250"),
          cmd(-.25, LEADING_MARK, "forced_dp", ms="250"),
          cmd(0, bytes.fromhex("0a0000004100"), "forced_dp", ms="250"),
          cmd(.25, TRAILING_MARK, "forced_dp", ms="250"), cmd(.5, SYNC, "forced_dp")]
    ip = [cmd(1, locate(0, 4), "ip"), cmd(1.5, LEADING_MARK, "ip"),
          cmd(2, bytes.fromhex("0a0000004000"), "ip", ms="250"),
          cmd(2.25, TRAILING_MARK, "ip", ms="250"), cmd(2.5, SYNC, "ip"), cmd(3, VCR, "ip")]
    for part in (0, 1):
        ip.extend([cmd(3.5+part, WRITE_VCI[part], "ip"), cmd(4+part, VCI[part], "ip")])
    return dp, ip


FULL_WRITE = bytes.fromhex("0a0008000000")
TAIL_WRITE = bytes.fromhex("0a0000004000")


def read_index(part, block, records):
    return [locate(part, block), POSITION, *([INDEX_READ, POSITION] * (records+2)),
            locate(part), POSITION]


def index_rows(raw, phase="ip", start=0):
    # TD8 请求 512 KiB，非末记录返回 GOOD，短尾记录及文件标记均可返回 CHECK。
    rows = [cmd(start + i/128, c, phase, ms="5") for i, c in enumerate(raw)]
    for i, c in enumerate(raw):
        if c == INDEX_READ and (raw[i-2] != INDEX_READ or raw[i+4:i+5] != [INDEX_READ]):
            rows[i]["status"] = CHECK
    return rows


def periodic_index(*writes):
    return [LEADING_MARK, *writes, TRAILING_MARK, POSITION, SYNC, VCR,
            *WRITE_VCI, POSITION, *VCI, VCR, locate(1), POSITION, FULL_STATUS]


def a2_home(dp_records=2, ip_records=3):
    dp = read_index(1, 44, dp_records)
    old = read_index(0, 4, 1)
    new = read_index(0, 4, ip_records)
    raw = [TEST_READY, MODE_DEVICE, VCR, VCR, *VCI, locate(1, 2), report.LABEL_READ,
           *dp, POSITION, SYNC, POSITION, *dp, locate(0, 2), report.LABEL_READ, *old,
           locate(0, 4), MODE_DEVICE, POSITION, LEADING_MARK, *([FULL_WRITE] * (ip_records-1)),
           TAIL_WRITE, TRAILING_MARK, POSITION, SYNC, POSITION, *new, VCR,
           VCI[0], WRITE_VCI[0], VCI[0], VCI[1], WRITE_VCI[1], VCI[1],
           *new, *dp, VCR, FULL_STATUS, POSITION, report.SPACE_EOD, POSITION, VCR]
    return raw


class A1WriterWindow(unittest.TestCase):
    def sample(self, period, gap, *, records=2, predecessor=True, initial=VCR):
        original = read_index(1, 21, records)
        history = [locate(1, 15), INDEX_READ, INDEX_READ, locate(1), POSITION] if predecessor else []
        end = [initial, report.SPACE_EOD, POSITION]
        dp = [TEST_READY, initial, *VCI, *original, *history, *original, *end,
              locate(1), LEADING_MARK, TAIL_WRITE, TRAILING_MARK, SYNC,
              POSITION, VCR, locate(1, 2), report.LABEL_READ, locate(0, 2), report.LABEL_READ,
              *read_index(0, 4, 1), initial]
        ip = [locate(0, 4), LEADING_MARK, TAIL_WRITE, TRAILING_MARK, SYNC, VCR,
              *WRITE_VCI, POSITION, *VCI, VCR, *read_index(0, 4, 1), *read_index(1, 41, 1), *end]
        rows = (index_rows(period, "dp") + gap + index_rows(dp, "forced_dp", 3)
                + index_rows(ip, start=5) + [cmd(8, UNLOAD), dict(tail()[1], offset_s="10")])
        stages = dict(all=dict(total=len(rows), s=12.25), dp=dict(total=len(period), s=1),
                      get=dict(total=len(gap), s=1), forced_dp=dict(total=len(dp), s=3),
                      ip=dict(total=len(ip), s=3), unload=dict(total=2, s=4.25))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        return rows, capture

    def measure(self, gap, *, periodic_block=21, **options):
        period = periodic_index(FULL_WRITE, TAIL_WRITE)
        if periodic_block is not None:
            period = period[:-3] + read_index(1, periodic_block, 2)[:-2]
        rows, capture = self.sample(period, gap, **options)
        return report.measure("A1", events(), rows, capture)["forced"]["joint"]

    def polled_sample(self, suffix=None, gap=None):
        period = periodic_index(FULL_WRITE, TAIL_WRITE)[:-1]
        poll = [op for raw in (TEST_READY, *POLL_QUERIES) for op in (FULL_STATUS, raw, FULL_STATUS)]
        if suffix is None:
            suffix = [FULL_STATUS] * 6 + poll + [FULL_STATUS]
        rows, capture = self.sample(period + suffix, gap or [], initial=report.LIST_VCR)
        for row in rows:
            if row["device"] == "TD8":
                row.update(task="ltfsd-drive-1", tid="42")
        return rows, capture

    def test_guarded_capacity_poll_is_timed_after_the_original_periodic_pr(self):
        rows, capture = self.polled_sample()
        data = report.measure("A1", events(), rows, capture)
        self.assertIn("admission", data["forced"]["joint"]["vcr_recheck_s"])
        periodic = data["periodic"]
        self.assertEqual(periodic["dp_end"]["from_vci_readback_s"], 0.0703125)
        self.assertEqual(periodic["trailing_poll"], dict(commands=22, span_s=0.1690625,
                                                          command_s=0.11, gap_s=0.0028125))
        self.assertEqual(periodic["observed_span_s"], 0.333125)

    def test_later_list_rechecks_do_not_bind_direct_admission_to_periodic_worker(self):
        rows, capture = self.polled_sample()
        first = next(r for r in rows if r["phase"] == "forced_dp" and r["cdb_hex"] == report.LIST_VCR.hex())
        first["cdb_hex"] = VCR.hex()
        rows[-2]["tid"] = "43"
        data = report.measure("A1", events(), rows, capture)
        self.assertNotIn("admission", data["forced"]["joint"]["vcr_recheck_s"])
        self.assertEqual(data["periodic"]["dp_end"]["from_vci_readback_s"], 0.0703125)
        self.assertEqual(data["periodic"]["trailing_poll"]["commands"], 22)

    def test_periodic_poll_cannot_span_another_foreground_phase(self):
        rows, capture = self.polled_sample()
        n = capture["stages"]["dp"]["total"]
        for phase, key in (("firstdp", "first_periodic"), ("dp", "periodic")):
            period = [dict(r, phase=phase) for r in rows[:n]]
            stages = dict(all=dict(total=n+3, s=12.25), hot=dict(total=1, s=1),
                          unload=capture["stages"]["unload"])
            stages[phase] = dict(total=n, s=1)
            for i in (1, n-24, n-1, n):
                with self.subTest(phase=phase, index=i):
                    hot = dict(cmd(i/128 - 0.002, locate(1, 17), "hot", ms="1"),
                               task="ltfsd-drive-2", tid="43")
                    sample = period[:i] + [hot] + period[i:] + rows[-2:]
                    data = report.measure("B-write", events(), sample, dict(capture, stages=stages))[key]
                    if i == n:  # 巡检完成后的独立请求不影响已测得的周期收尾。
                        self.assertEqual(data["trailing_poll"]["commands"], 22)
                    else:
                        self.assertIsNone(data["dp_end"])
                        self.assertNotIn("trailing_poll", data)

    def test_single_record_periodic_poll_needs_identity_only_for_end_timing(self):
        rows, capture = self.polled_sample()
        period = rows[:capture["stages"]["dp"]["total"]]
        del period[1]  # 单条短记录索引，仍有完整查位和保护。
        data = report.measure("B-write", events(), period + tail())
        self.assertEqual(data["periodic"]["dp_end"]["from_vci_readback_s"], 0.0703125)
        del period[-1]["tid"]
        data = report.measure("B-write", events(), period + tail())
        self.assertEqual(data["periodic"]["index_writes"], 1)
        self.assertIsNone(data["periodic"]["dp_end"])
        self.assertNotIn("trailing_poll", data["periodic"])

    def test_capacity_poll_requires_the_same_drive_worker_through_listed_admission(self):
        rows, capture = self.polled_sample()
        n = capture["stages"]["dp"]["total"]
        for index in (0, n-23, n-22, n-1, n, n+1, -2):
            for field, value in (("task", "ltfsd-drive-2"), ("tid", "43"), ("node", "two")):
                with self.subTest(index=index, field=field), self.assertRaises(ValueError):
                    changed = rows.copy()
                    changed[index] = dict(changed[index], **{field: value})
                    report.measure("A1", events(), changed, capture)
        for field, value in (("task", ""), ("task", "ltfsd-drive-pro"), ("tid", "0"),
                             ("tid", ""), ("node", "")):
            with self.subTest(field=field, value=value), self.assertRaises(ValueError):
                report.measure("A1", events(), [dict(row, **{field: value}) for row in rows], capture)

    def test_capacity_poll_cannot_replace_or_extend_the_periodic_pr(self):
        rows, capture = self.polled_sample()
        n = capture["stages"]["dp"]["total"]
        suffix = [bytes.fromhex(r["cdb_hex"]) for r in rows[n-28:n]]
        for i in range(len(suffix)):
            with self.subTest(missing=i), self.assertRaises(ValueError):
                report.measure("A1", events(), *self.polled_sample(suffix[:i] + suffix[i+1:]))
        swapped = suffix.copy()
        swapped[10], swapped[13] = swapped[13], swapped[10]
        for bad in (swapped, [FULL_STATUS] + suffix, suffix + suffix[6:], suffix + [FULL_STATUS],
                    [report.PR_KEYS, report.PR_RESERVATION] + suffix[6:],
                    suffix[:9] + [POSITION] + suffix[9:]):
            with self.subTest(suffix=bad), self.assertRaises(ValueError):
                report.measure("A1", events(), *self.polled_sample(bad))
        for change in (dict(status=CHECK), dict(offset_s="2.1"), dict(duration_ms="500")):
            changed = rows.copy()
            changed[n-2] = dict(changed[n-2], **change)
            with self.subTest(change=change), self.assertRaises(ValueError):
                report.measure("A1", events(), changed, capture)
        with self.assertRaises(ValueError):
            report.measure("A1", events(), *self.polled_sample(gap=index_rows([FULL_STATUS], "get", 1)))

    def test_cli_reports_guarded_poll_and_rejects_missing_issuer(self):
        rows, capture = self.polled_sample()
        with TemporaryDirectory() as root:
            base = Path(root) / "sample"
            trace = base.with_suffix(".csv")
            log = base.with_suffix(".move.events")
            log.write_text("".join(json.dumps(event) + "\n" for event in events()))
            base.with_suffix(".json").write_text(json.dumps(dict(capture, arm=base.name)))

            def run():
                with trace.open("w", newline="") as stream:
                    writer = csv.DictWriter(stream, fieldnames=rows[0].keys())
                    writer.writeheader()
                    writer.writerows(rows)
                return subprocess.run([sys.executable, "-B", report.__file__, "A1", log, trace],
                                      capture_output=True, text=True)

            good = run()
            self.assertEqual(good.returncode, 0, good.stderr)
            self.assertEqual(json.loads(good.stdout)["periodic"]["trailing_poll"]["commands"], 22)
            del rows[capture["stages"]["dp"]["total"]-1]["tid"]
            bad = run()
            self.assertEqual((bad.returncode, bad.stdout), (2, ""))
            self.assertIn("缺少原周期直接 VCR 基准", bad.stderr)

    def test_direct_vcr_keeps_periodic_increment_after_queries_or_get(self):
        for raw in ([FULL_STATUS], [locate(1, 17), bytes.fromhex("080100000400")], [SYNC]):
            gap = index_rows(raw, "get", 1)
            with self.subTest(gap=raw):
                self.assertEqual(self.measure(gap)["writer_crossings"], 2)
                with self.assertRaisesRegex(ValueError, "DP 增量起点不一致"):
                    self.measure(gap, periodic_block=22)
            for bad in (dict(predecessor=False), dict(records=1), dict(records=3),
                        dict(periodic_block=None, records=1)):
                with self.subTest(gap=raw, change=bad), self.assertRaises(ValueError):
                    self.measure(gap, **bad)

    def test_listed_admission_cannot_borrow_vcr_across_foreground_commands(self):
        # 仅查卷尾而未逐记录复读的周期收尾具有直接 VCR 基准。
        args = dict(periodic_block=None, initial=report.LIST_VCR)
        probe = dict(cmd(1, audit.INQUIRY_SERIAL, "get"), source="bg")
        self.assertIn("admission", self.measure([probe], **args)["vcr_recheck_s"])
        for raw in ([FULL_STATUS], [locate(1, 17), bytes.fromhex("080100000400")]):
            with self.subTest(gap=raw), self.assertRaises(ValueError):
                self.measure(index_rows(raw, "get", 1), **args)

    def test_original_writer_cannot_reuse_periodic_increment_after_load_or_write(self):
        for raw in ([UNLOAD, audit.LOAD], [TAIL_WRITE], [LEADING_MARK, FULL_STATUS]):
            with self.subTest(gap=raw), self.assertRaises(ValueError):
                self.measure(index_rows(raw, "get", 1))


class A2LoadWindow(unittest.TestCase):
    def layout(self, prior, *, label_first=False):
        home = a2_home()
        if not label_first:
            del home[6:8]
        raw = [audit.LOAD, *prior, locate(1, 40), bytes.fromhex("080100000400"), *home, UNLOAD]
        lane = [audit.Command(i*100, i*100+90, 10, c, row["status"])
                for i, (c, row) in enumerate(zip(raw, index_rows(raw)))]
        return audit.layout(lane, 44)

    def test_get_precedes_label_first_admission_with_or_without_prior_dp(self):
        for prior in ([], read_index(1, 44, 2)[:-2]):
            with self.subTest(prior=bool(prior)):
                result = self.layout(prior, label_first=True)
                self.assertEqual(result["prior_label_locates"]["dp"], 1)
                self.assertEqual(result["start_ns"], (len(prior)+11)*100)

    def test_multi_record_read_before_get_keeps_each_position(self):
        prior = read_index(1, 44, 2)[:-2]
        self.assertEqual(self.layout(prior)["prior_read_check_conditions"], 3)
        for i, c in enumerate(prior):
            if c == POSITION:
                for replacement in ([], [POSITION, POSITION], [MODE_DEVICE, POSITION]):
                    with self.subTest(at=i, replacement=replacement), self.assertRaises(ValueError):
                        self.layout(prior[:i] + replacement + prior[i+1:])

    def test_periodic_eod_must_be_complete_and_direct_get_keeps_dp_evidence(self):
        prefix = [locate(1), POSITION, POSITION]
        period = periodic_index(FULL_WRITE, TAIL_WRITE)
        self.layout(prefix + period, label_first=True)
        read = read_index(1, 44, 2)[:-2]
        for prior in (period[:-2] + read, periodic_index(FULL_WRITE, FULL_WRITE),
                      periodic_index(FULL_WRITE, FULL_WRITE, TAIL_WRITE)):
            with self.subTest(prior=prior), self.assertRaises(ValueError):
                self.layout(prefix + prior, label_first=True)

    def test_periodic_writes_also_constrain_pre_get_readback(self):
        read = read_index(1, 44, 2)[:-2]
        prefix = [locate(1), POSITION, POSITION]
        def sample(*writes):
            return self.layout(prefix + periodic_index(*writes)[:-3] + read)

        self.assertEqual(sample(FULL_WRITE, TAIL_WRITE)["prior_read_check_conditions"], 3)
        for writes in ((FULL_WRITE, FULL_WRITE), (FULL_WRITE, FULL_WRITE, TAIL_WRITE), (TAIL_WRITE,)):
            with self.subTest(writes=writes), self.assertRaises(ValueError):
                sample(*writes)


class ReturnTiming(unittest.TestCase):
    def test_a2_positioned_single_record_reads_match_short_dp_and_ip_writes(self):
        home = a2_home(1, 1)
        del home[6:8]  # 无前置 DP 卷标
        period = index_rows(periodic_index(TAIL_WRITE), "dp", -1)
        rows = index_rows(home)
        self.assertEqual(report.measure("A2", events(), period + rows + tail())["forced"]["index_writes"], 1)
        written = home.index(TAIL_WRITE)
        both_ip = rows.copy()
        for i, c in enumerate(home):
            if c == locate(1, 44) or (i > written and c == locate(0, 4)):
                bad = rows.copy()
                bad[i+4] = dict(rows[i+4], status=GOOD)
                if c == locate(0, 4):
                    both_ip[i+4] = bad[i+4]
                with self.subTest(read=i), self.assertRaises(ValueError):
                    report.measure("A2", events(), period + bad + tail())
        with self.assertRaises(ValueError):
            report.measure("A2", events(), period + both_ip + tail())

    def test_a2_same_dp_matches_the_last_periodic_write(self):
        def measure(*writes):
            rows = index_rows(periodic_index(*writes), "dp", -1) + index_rows(a2_home())
            return report.measure("A2", events(), rows + tail())

        self.assertEqual(measure(FULL_WRITE, TAIL_WRITE)["forced"]["index_writes"], 3)
        for writes in ((FULL_WRITE, FULL_WRITE, TAIL_WRITE), (FULL_WRITE, FULL_WRITE), (TAIL_WRITE,)):
            with self.subTest(writes=writes), self.assertRaises(ValueError):
                measure(*writes)

    def test_a2_same_dp_matches_observed_periodic_opening(self):
        def measure(block, writes):
            period = periodic_index(*writes)[:-3] + read_index(1, block, len(writes))[:-2]
            rows = index_rows(period, "dp", -1) + index_rows(a2_home(len(writes)))
            return report.measure("A2", events(), rows + tail())

        for writes in ((TAIL_WRITE,), (FULL_WRITE, TAIL_WRITE)):
            with self.subTest(writes=writes):
                self.assertEqual(measure(44, writes)["periodic"]["index_writes"], len(writes))
                with self.assertRaises(ValueError):
                    measure(42, writes)

    def test_a2_get_keeps_periodic_dp_identity_and_record_boundaries(self):
        get = [locate(1, 37), bytes.fromhex("080100000400")]

        def measure(block=44, records=2, gap=get, writes=(FULL_WRITE, TAIL_WRITE)):
            periodic = periodic_index(*writes)[:-3] + read_index(1, block, len(writes))[:-2]
            dp = index_rows(periodic, "dp")
            if writes[-1] == FULL_WRITE:
                dp[-4]["status"] = GOOD
            between = index_rows(gap, "get", 1)
            ip = index_rows(a2_home(records), start=4)
            rows = dp + between + ip + [cmd(8, UNLOAD), dict(tail()[1], offset_s="10")]
            stages = dict(all=dict(total=len(rows), s=12.25), dp=dict(total=len(dp), s=1),
                          get=dict(total=len(between), s=1), ip=dict(total=len(ip), s=6),
                          unload=dict(total=2, s=4.25))
            capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
            return report.measure("A2", events(), rows, capture)["forced"]

        self.assertEqual(measure()["index_writes"], 3)
        for change in (dict(block=42, records=3), dict(block=42), dict(records=3),
                       dict(writes=(FULL_WRITE, FULL_WRITE))):
            with self.subTest(change=change), self.assertRaises(ValueError):
                measure(**change)
        # A new load or an intervening write has its own DP boundary.
        for gap in ([UNLOAD, audit.LOAD], [TAIL_WRITE]):
            with self.subTest(gap=gap):
                self.assertEqual(measure(block=42, gap=gap)["index_writes"], 3)

    def test_a2_distinguishes_dp_old_ip_and_both_new_ip_reads(self):
        forced = report.measure("A2", events(), index_rows(a2_home()) + tail())["forced"]
        self.assertEqual(forced["index_writes"], 3)
        self.assertTrue(forced["final_dp_eod_recheck"])

    def test_a2_rejects_short_intermediate_write_and_conflicting_reads(self):
        raw = a2_home()
        for i, c in enumerate(raw):
            if c == FULL_WRITE:
                with self.subTest(short=i), self.assertRaises(ValueError):
                    report.measure("A2", events(), index_rows(raw[:i] + [TAIL_WRITE] + raw[i+1:]) + tail())
            if c in (POSITION, INDEX_READ, SYNC, LEADING_MARK, TRAILING_MARK):
                with self.subTest(missing=i), self.assertRaises(ValueError):
                    report.measure("A2", events(), index_rows(raw[:i] + raw[i+1:]) + tail())
        for part, block in ((1, 44), (0, 4)):
            reads = [i for i, c in enumerate(raw) if c == locate(part, block) and raw[i+1] == POSITION]
            for first in reads if part else reads[1:]:
                i = first + 4
                for bad in (raw[:i] + raw[i+2:], raw[:i] + [INDEX_READ, POSITION] + raw[i:]):
                    with self.subTest(first=first), self.assertRaises(ValueError):
                        report.measure("A2", events(), index_rows(bad) + tail())
                for pos, wrong in ((first+2, GOOD), (i, CHECK)):
                    rows = index_rows(raw)
                    rows[pos]["status"] = wrong
                    with self.subTest(wrong=pos), self.assertRaises(ValueError):
                        report.measure("A2", events(), rows + tail())

    def test_return_counts_include_pr_and_probes_but_exclude_periodic_work(self):
        probe = dict(cmd(2, report.DRIVE_INQUIRIES[0], "ip"), source="bg")
        rows = periodic_commit() + [
                cmd(-1, locate(0), "dp"), dict(probe, phase="dp", offset_s="-.5"),
                cmd(1, locate(1, 2), "ip"), probe, dict(probe, device="HH8"),
                cmd(2, FULL_STATUS, "ip"), cmd(3, locate(1, 4), "ip"),
                cmd(4, locate(0, 2), "ip"), cmd(5, locate(1, 2), "ip"),
                tail()[0], dict(probe, device="robot", phase="unload", offset_s="7"), tail()[1]]
        result = report.measure("B-write", events(), rows)
        self.assertEqual(result["periodic"]["index_writes"], 1)
        self.assertEqual(result["forced"]["index_writes"], 0)
        self.assertEqual(result["return_commands"], {
            "TD8": {"fg": 6, "bg": 1}, "HH8": {"fg": 0, "bg": 1}, "robot": {"fg": 1, "bg": 1},
        })
        self.assertEqual(result["forced"]["observed_partition_changes"], 2)
        self.assertIsNone(result["cpu_s"])
        self.assertIsNone(result["fdb_s"])

    def test_clean_role_has_no_attribute_writes_and_counts_client_only_once(self):
        for role in ["B-read", "B-write"]:
            row = report.measure(role, events(), tail())
            self.assertEqual(row["client_s"],10.25)
            self.assertEqual(row["wait_move_s"],1.5)
            self.assertEqual(row["move_s"],0.5)
            self.assertEqual(row["forced"]["attribute_writes"],0)
            self.assertIsNone(row["forced"]["vci_window_s"])
            self.assertIsNone(row["periodic"])
            self.assertFalse(row["authorization"])

    def test_client_edges_are_individually_known_only_on_a_shared_timeline(self):
        issued = [cmd(2, TEST_READY, "ip")] + tail()
        stages = dict(all=dict(total=3, s=11.25), ip=dict(total=1, s=5), unload=dict(total=2, s=5.25))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        sample = report.measure("B-read", events(), issued, capture)
        self.assertEqual(sample["client_to_drive_s"], 1)
        self.assertEqual(sample["move_to_client_s"], 2.75)
        self.assertEqual(sample["client_edges_s"], 3.75)
        unknown = report.measure("B-read", events(), issued)
        self.assertIsNone(unknown["client_to_drive_s"])
        self.assertIsNone(unknown["move_to_client_s"])

    def test_return_only_capture_must_reproduce_rounding_of_both_wall_clock_stamps(self):
        trace = events()
        for event in trace:
            event["start_ns"] += 1_750_000_000_000_000_000
        # 客户端末次库存请求比整秒晚 9 ns，在采集器的秒时间戳中被舍去。
        trace[-1]["start_ns"] += 9
        rows = full_pair()[1] + tail()
        stages = dict(all=dict(total=12, s=10.25), ip=dict(total=10, s=6), unload=dict(total=2, s=4.25))
        capture = dict(clock=[0, 0, 0], stages=stages, begin=1750000000.0, end=1750000010.25,
                       **{"return": 10.25})
        sample = report.measure("A2", trace, rows, capture)
        self.assertEqual(sample["client_s"], 10.250000009)
        self.assertEqual(sample["client_to_drive_s"], 1)
        self.assertEqual(sample["move_to_client_s"], 1.750000009)
        # 即使命令总数与 CSV 同步增加，归槽专用采集也不能包含先前的热写。
        write = cmd(-.5, bytes.fromhex("0a0000004000"), "hot", ms="200")
        mixed = dict(stages, all=dict(total=13, s=10.25), hot=dict(total=1, s=1))
        with self.assertRaises(ValueError):
            report.measure("A2", trace, [write] + rows, dict(capture, stages=mixed))
        # 探测也按发起时刻归入采集窗口，不能借用设备分段的时间容差。
        for at, phase in ((-.000001, "ip"), (10.25, "unload")):
            probe = dict(cmd(at, report.DRIVE_INQUIRIES[0], phase), source="bg")
            extra = dict(stages, all=dict(total=13, s=10.25))
            extra[phase] = dict(stages[phase], total=stages[phase]["total"]+1)
            broken = [probe] + rows if at < 0 else rows + [probe]
            with self.subTest(at=at), self.assertRaises(ValueError):
                report.measure("A2", trace, broken, dict(capture, stages=extra))
        for invalid in (dict(begin=None), dict(end=1750000010.2500002),
                        dict(begin=1750000001.0, end=1750000011.25),
                        {"return": 10.249999999},
                        dict(stages=dict(stages, hot=dict(total=0, s=0))),
                        dict(stages=dict(stages, all=dict(total=12, s=10.249999999))),
                        dict(stages=dict(stages, ip=dict(total=10, s=5.999999999)))):
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                report.measure("A2", trace, rows, dict(capture, **invalid))
        # 两端转换成双精度秒后仍相差 10.25 秒，但误差 239 ns 已超过一个时钟间隔。
        trace[0]["start_ns"] += 129
        trace[-1]["start_ns"] += 359
        capture.update(begin=1750000000.0000002, end=1750000010.2500002)
        with self.assertRaises(ValueError):
            report.measure("A2", trace, rows, capture)

    def test_role_comes_from_the_original_unload_even_when_the_receipt_omits_it(self):
        writer = (1 << 63) + 1
        for scenario, epoch, role in (("B-read", None, "reader"), ("B-write", writer, "writer")):
            sample = report.measure(scenario, polled_unload(epoch), tail())
            self.assertEqual(sample["unload_role"], role)
            self.assertEqual(sample["scenario_source"], "operator")
            with self.assertRaises(ValueError):
                report.measure(scenario, polled_unload(None if epoch else writer), tail())
            self.assertIsNone(report.measure(scenario, events(), tail())["unload_role"])
        for epoch in (0, True, "1", 1 << 64):
            with self.assertRaises(ValueError):
                report.measure("B-write", polled_unload(epoch), tail())
        with self.assertRaises(ValueError):
            report.measure("A2", polled_unload(), full_pair()[1] + tail())

    def test_polled_unload_keeps_original_volume_command_epoch_and_settlement(self):
        epoch = (1 << 63) + 1
        for i, updates in ((2, dict(volume="other")), (3, dict(command="reissued")),
                           (4, dict(writer_epoch=epoch+1)), (4, dict(settled=False)),
                           (2, dict(settled=True)), (3, dict(settled=1))):
            trace = polled_unload(epoch)
            trace[i]["response"]["execution"]["unload"].update(updates)
            with self.subTest(changes=updates), self.assertRaises(ValueError):
                report.measure("B-write", trace, tail())
        trace = polled_unload(epoch)
        trace[3]["response"]["execution"].update(phase="moving", command="other-move")
        trace[3]["response"]["execution"]["unload"]["settled"] = True
        with self.assertRaises(ValueError):
            report.measure("B-write", trace, tail())
        sample = report.measure("B-write", polled_unload(epoch), tail())
        self.assertTrue(sample["unload_settled"])
        self.assertIsNone(report.measure("B-write", events(), tail())["unload_settled"])
        for field in ("writer_epoch", "command", "volume"):
            trace = polled_unload(epoch)
            for event in trace[2:5]:
                del event["response"]["execution"]["unload"][field]
            self.assertIsNone(report.measure("B-write", trace, tail())["unload_role"])

    def test_consistent_request_across_polls_must_still_match_response_scope(self):
        stages = dict(all=dict(total=2, s=10.25), unload=dict(total=2, s=4.25))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        for field in ("library", "namespace"):
            trace = planned_return()
            for event in trace[1:-1]:
                event["response"]["request"][field] = "other"
            with self.subTest(field=field), self.assertRaises(ValueError):
                report.measure("B-read", trace, tail(), capture)

    def test_both_inventory_assignments_must_match_original_tape_and_scope(self):
        trace = planned_return()
        for index in (0, -1):
            tape = trace[index]["response"]["tape"]
            tape.update(library="library", library_serial="library", namespace="ns", tapeid="vol",
                        assignment=dict(library="library", namespace="ns", volume="v", barcode="vol"))
            self.assertTrue(report.measure("B-read", trace, tail())["unload_settled"])
            for obj, fields in ((tape, ("library", "library_serial", "namespace", "tapeid")),
                                (tape["assignment"], ("library", "namespace", "volume", "barcode"))):
                for field in fields:
                    saved, obj[field] = obj[field], "other"
                    with self.subTest(index=index, field=field), self.assertRaises(ValueError):
                        report.measure("B-read", trace, tail())
                    obj[field] = saved

    def test_execution_plan_matches_original_drive_volume_and_home(self):
        trace = planned_return()
        plan = trace[2]["response"]["execution"]["plan"]
        self.assertTrue(report.measure("B-read", trace, tail())["unload_settled"])
        for invalid in (dict(source=dict(plan["source"], address=2)),
                        dict(source=dict(plan["source"], address=True)),
                        dict(source=dict(plan["source"], drive_serial=None)),
                        dict(source=dict(plan["source"], kind="storage")),
                        dict(destination=dict(plan["destination"], address=1008)),
                        dict(destination=dict(plan["destination"], kind="drive")),
                        dict(home_address=1008), dict(volume="other"), dict(barcode="other")):
            trace[2]["response"]["execution"]["plan"] = dict(plan, **invalid)
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                report.measure("B-read", trace, tail())
        trace[2]["response"]["execution"]["plan"] = plan
        trace[3]["response"]["execution"]["plan"] = dict(plan, source=dict(plan["source"], drive_serial="other"))
        with self.assertRaises(ValueError):
            report.measure("B-read", trace, tail())

    def test_receipt_cannot_name_a_different_move_unload_or_volume(self):
        trace = planned_return()
        receipt = trace[-2]["response"]["result"]
        receipt.update(move_command="original-move", unload_command="original-unload", volume="v")
        self.assertTrue(report.measure("B-read", trace, tail())["unload_settled"])
        for field in ("move_command", "unload_command", "volume"):
            trace[-2]["response"]["result"] = dict(receipt, **{field: "other"})
            with self.subTest(field=field), self.assertRaises(ValueError):
                report.measure("B-read", trace, tail())

    def test_endpoint_locations_match_drive_and_actual_slot_in_original_map(self):
        trace = planned_return()
        start, finish = (trace[i]["response"]["tape"] for i in (0, -1))
        start.update(location_kind="drive", location=dict(address=1, barcode="vol", element_type=4, home_slot=None))
        finish.update(location_kind="homeslot", location=dict(address=1007, barcode="vol", element_type=2, home_slot=7))
        self.assertTrue(report.measure("B-read", trace, tail())["unload_settled"])
        for tape, wrong_kind, slot in ((start, "homeslot", 7), (finish, "drive", 8)):
            for obj, field, bad in ((tape, "location_kind", wrong_kind), (tape["location"], "barcode", "other"),
                                    (tape["location"], "address", 2), (tape["location"], "element_type", 3),
                                    (tape["location"], "home_slot", slot)):
                saved, obj[field] = obj[field], bad
                with self.subTest(field=field, kind=wrong_kind), self.assertRaises(ValueError):
                    report.measure("B-read", trace, tail())
                obj[field] = saved
        elements = trace[2]["response"]["execution"]["plan"]["map"]
        elements["storage_count"] = 6
        with self.assertRaises(ValueError):
            report.measure("B-read", trace, tail())
        for field in ("from", "address"):
            trace = events()
            owner = trace[-2]["response"]["result"] if field == "from" else trace[0]["response"]["tape"]
            owner[field] = True
            with self.assertRaises(ValueError):
                report.measure("B-read", trace, tail())

    def test_settled_unload_cannot_precede_the_device_completion(self):
        stages = dict(all=dict(total=2, s=10.25), unload=dict(total=2, s=4.25))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        self.assertTrue(report.measure("B-read", polled_unload(), tail(), capture)["unload_settled"])
        early = polled_unload()
        early[3]["response"]["execution"]["unload"]["settled"] = True
        with self.assertRaises(ValueError):
            report.measure("B-read", early, tail(), capture)
        wrong = polled_unload()
        wrong[3]["response"]["epoch"] = 2
        with self.assertRaises(ValueError):
            report.measure("B-read", wrong, tail(), capture)

    def test_unsettled_poll_started_after_move_contradicts_the_trace(self):
        stages = dict(all=dict(total=2, s=10.25), unload=dict(total=2, s=4.25))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        trace = polled_unload()
        trace[4]["response"] = trace[3]["response"]
        trace[4]["start_ns"] = 7_900_000_000  # 请求在 MOVE 之前，响应在其之后。
        self.assertIsNone(report.measure("B-read", trace, tail(), capture)["unload_settled"])
        trace[4]["start_ns"] = 8_100_000_000
        with self.assertRaises(ValueError):
            report.measure("B-read", trace, tail(), capture)

    def test_debt_scenarios_measure_only_final_pair_and_keep_maintenance_separate(self):
        for key in ('A1', 'A2', 'A3'):
            dp, ip = full_pair()
            work = ip if key == "A2" else dp + ip
            commit = periodic_commit()
            rows = commit + work + tail()
            if key != "A2":
                wrong = [dict(r) for r in rows]
                i = len(commit) + 1
                wrong[i]['cdb_hex'], wrong[i+1]['cdb_hex'] = wrong[i+1]['cdb_hex'], wrong[i]['cdb_hex']
                with self.assertRaises(ValueError):
                    report.measure(key, events(), wrong)
            result = report.measure(key, events(), rows)
            self.assertEqual(result["forced"]["vci_window_s"],1.5)
            self.assertEqual(result["periodic"]["vcr_s"],0.5)
            self.assertEqual(result["forced"]["write_attribute_s"],1.0)
            self.assertEqual(result["forced"]["vcr_s"],0.5)
            self.assertEqual(result["client_s"],10.25)
            with self.assertRaises(ValueError):
                report.measure(key, events(), rows[:-3]+tail())

    def test_a2_requires_one_ip_commit_and_exact_vci_pair(self):
        _, ip = full_pair()
        self.assertEqual(report.measure("A2", events(), ip + tail())["forced"]["index_writes"], 1)
        for pos, replacement in [(0, locate(1, 4)), (0, locate(0, 5)), (1, TRAILING_MARK),
                                 (2, bytes.fromhex("0a0008000100")), (3, LEADING_MARK),
                                 (6, bytes.fromhex("8d0000000000000000000000004f0000"))]:
            bad = ip.copy()
            bad[pos] = dict(ip[pos], cdb_hex=replacement.hex())
            with self.subTest(pos=pos, replacement=replacement), self.assertRaises(ValueError):
                report.measure("A2", events(), bad + tail())
        for pos in range(len(ip)):
            with self.subTest(missing=pos), self.assertRaises(ValueError):
                report.measure("A2", events(), ip[:pos] + ip[pos+1:] + tail())
        for extra in (LEADING_MARK, SYNC, locate(1), bytes.fromhex("0a0000004000")):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                report.measure("A2", events(), [cmd(.5, extra, "ip")] + ip + tail())

    def test_a2_checks_the_old_index_and_readbacks_around_ip_overwrite(self):
        records = [POSITION, *([INDEX_READ, POSITION] * 3)]
        dp = [locate(1, 44), *records, locate(1), POSITION]
        ip = [locate(0, 4), *records, locate(0), POSITION]
        admission = [TEST_READY, MODE_DEVICE, VCR, VCR, *VCI]
        prepare = [POSITION, SYNC, POSITION, *dp, locate(1, 2), report.LABEL_READ,
                   locate(0, 2), report.LABEL_READ, *ip]
        commit = [locate(0, 4), MODE_DEVICE, POSITION, LEADING_MARK, bytes.fromhex("0a0000004000"),
                  TRAILING_MARK, POSITION, SYNC, POSITION, *ip, VCR]
        pair = [VCI[0], WRITE_VCI[0], VCI[0], VCI[1], WRITE_VCI[1], VCI[1]]
        finish = [*ip, *dp, VCR, FULL_STATUS, POSITION, VCR]

        def measure(raw):
            rows = [cmd(i/32, c, "ip", ms="20") for i, c in enumerate(raw)]
            for row in rows:
                if row["cdb_hex"] == INDEX_READ.hex():
                    row["status"] = CHECK
            return report.measure("A2", events(), rows + tail())["forced"]

        for first in (dp, [POSITION, *dp], dp[1:]):
            raw = admission + first + prepare + commit + pair + finish
            self.assertEqual(measure(raw)["index_writes"], 1)
            current = measure(raw[:-1] + [FULL_STATUS, report.SPACE_EOD, FULL_STATUS, POSITION, VCR])
            self.assertTrue(current["final_dp_eod_recheck"])
            self.assertEqual(current["eod_space_s"], .02)
            self.assertFalse(measure(raw)["final_dp_eod_recheck"])
        for bad in ([report.SPACE_EOD, VCR], [POSITION, VCR], [VCR, report.SPACE_EOD, POSITION],
                    [report.SPACE_EOD, POSITION, VCR, POSITION]):
            with self.subTest(checks=bad), self.assertRaises(ValueError):
                measure(raw[:-1] + bad)
        for first in (dp[2:], [POSITION, dp[0], *dp[2:]], [POSITION, *dp[1:]]):
            with self.subTest(first=first), self.assertRaises(ValueError):
                measure(admission + first + prepare + commit + pair + finish)
        with self.assertRaises(ValueError):
            measure(admission + [POSITION, *dp[:-1]] + prepare[1:] + commit + pair + finish)
        prefix = admission + dp + prepare
        for bad in (commit[1:], commit[:3] + commit[4:], commit[:7] + commit[8:],
                    commit[:9] + commit[-1:]):
            with self.assertRaises(ValueError):
                measure(prefix + bad + pair + finish)
        for bad in (pair[1:], pair[:3] + pair[4:], pair + finish[:-1]):
            with self.assertRaises(ValueError):
                measure(prefix + commit + bad + finish)

    def test_a2_dp_label_before_first_full_requires_the_same_full_across_the_barrier(self):
        records = [POSITION, *([INDEX_READ, POSITION] * 3)]
        dp = [locate(1, 44), *records, locate(1), POSITION]
        ip = [locate(0, 4), *records, locate(0), POSITION]
        label = [locate(1, 2), report.LABEL_READ]
        ready = [TEST_READY, MODE_DEVICE, VCR, VCR, *VCI]
        verify = [POSITION, SYNC, POSITION, *dp, locate(0, 2), report.LABEL_READ, *ip]
        commit = [locate(0, 4), MODE_DEVICE, POSITION, LEADING_MARK, bytes.fromhex("0a0000004000"),
                  TRAILING_MARK, POSITION, SYNC, POSITION, *ip, VCR]
        pair = [VCI[0], WRITE_VCI[0], VCI[0], VCI[1], WRITE_VCI[1], VCI[1]]
        finish = [*ip, *dp, VCR, FULL_STATUS, POSITION, report.SPACE_EOD, POSITION, VCR]

        def measure(opening, rest=verify, end=finish, update=commit):
            raw = ready + opening + rest + update + pair + end
            rows = [cmd(i/32, c, "ip", ms="20") for i, c in enumerate(raw)]
            for row in rows:
                if row["cdb_hex"] in (INDEX_READ.hex(), report.LABEL_READ.hex()):
                    row["status"] = CHECK
            return report.measure("A2", events(), rows + tail())["forced"]

        opening = [label[0], FULL_STATUS, label[1], *dp]
        sample = measure(opening)
        self.assertEqual(sample["index_writes"], 1)
        self.assertEqual(sample["observed_partition_changes"], 2)
        self.assertTrue(sample["final_dp_eod_recheck"])
        for broken in ([label[0], *dp], [label[1], *dp], [locate(1, 3), label[1], *dp],
                       label + label + dp, label + [VCR] + dp, label + dp[1:],
                       label + [locate(1, 45)] + dp[1:], label + [dp[0]] + dp[2:],
                       label + dp[:-1], label + dp[:2] + dp[3:]):
            with self.subTest(opening=broken), self.assertRaises(ValueError):
                measure(broken)
        for broken in (verify[2:], verify[:3] + verify[4:],
                       verify[:3] + dp + label + verify[3+len(dp):]):
            with self.subTest(verify=broken), self.assertRaises(ValueError):
                measure(opening, rest=broken)
        for broken in (finish[:-2] + [VCR], finish[:-3] + [VCR], ip + [VCR, FULL_STATUS, POSITION, VCR]):
            with self.subTest(finish=broken), self.assertRaises(ValueError):
                measure(opening, end=broken)
        # 旧 IP、写入和屏障、两次 IP 回读与最后一次 DP 实读都须在原处查位。
        for segment, commands in (("rest", verify), ("update", commit), ("end", finish)):
            for i, cdb in enumerate(commands):
                if cdb in (POSITION, MODE_DEVICE, FULL_STATUS):
                    with self.subTest(segment=segment, missing=i), self.assertRaises(ValueError):
                        measure(opening, **{segment: commands[:i] + commands[i+1:]})
                if cdb != POSITION or i+1 == len(commands):
                    continue
                swapped = commands.copy()
                swapped[i], swapped[i+1] = swapped[i+1], swapped[i]
                with self.subTest(segment=segment, position=i), self.assertRaises(ValueError):
                    measure(opening, **{segment: swapped})

    def test_periodic_commit_requires_ordered_marks_barrier_and_exact_vci_without_final_pr(self):
        record = bytes.fromhex("0a0000004000")
        raw = [LEADING_MARK, record, TRAILING_MARK, POSITION, SYNC, VCR, *WRITE_VCI, *VCI]
        for phase, field in (("firstdp", "first_periodic"), ("dp", "periodic")):
            def measure(sequence):
                rows = [cmd(-20+i, c, phase) for i, c in enumerate(sequence)]
                return report.measure("A2", events(), rows + full_pair()[1] + tail())[field]

            self.assertIsNone(measure(raw)["dp_end"])
            for invalid in (raw[:2] + [SYNC, POSITION, TRAILING_MARK] + raw[5:],
                            raw[:6] + [b"\x8d" + bytes(15)] + raw[7:],
                            raw[:-2] + list(reversed(VCI)), raw[:1] + [bytes.fromhex("0a0008000100")] + raw[2:]):
                with self.subTest(phase=phase), self.assertRaises(ValueError):
                    measure(invalid)
            for omitted in (0, 1, 2, 4, 5, 6, 7, 8, 9):
                with self.subTest(phase=phase, omitted=omitted), self.assertRaises(ValueError):
                    measure(raw[:omitted] + raw[omitted+1:])

    def test_clean_return_keeps_two_periodic_multi_record_commits_separate(self):
        raw = periodic_index(FULL_WRITE, TAIL_WRITE)
        rows = index_rows(raw, "firstdp", -2) + index_rows(raw, "dp", -1)
        for scenario in ("B-read", "B-write"):
            result = report.measure(scenario, events(), rows + tail())
            for name in ("first_periodic", "periodic"):
                self.assertEqual(result[name]["index_writes"], 2)
                self.assertFalse(result[name]["dp_end"]["vcr_after_position"])
            self.assertEqual(result["forced"]["index_writes"], 0)
        for field in ([TAIL_WRITE], [FULL_WRITE, POSITION], [FULL_WRITE, VCR]):
            with self.subTest(field=field), self.assertRaises(ValueError):
                report.measure("B-write", events(), index_rows(raw[:1] + field + raw[2:], "dp", -1) + tail())
        for count in (1, 2, 3):
            verify = raw[:-3] + read_index(1, 42, count)[:-2] + [FULL_STATUS]
            rows = index_rows(verify, "dp", -1) + tail()
            if count == 2:
                self.assertIsNone(report.measure("B-write", events(), rows)["periodic"]["dp_end"])
            else:
                with self.subTest(reads=count), self.assertRaises(ValueError):
                    report.measure("B-write", events(), rows)

    def test_periodic_multi_record_readback_requires_complete_positioned_sequence(self):
        prepare = [locate(1), POSITION, POSITION]
        commit = periodic_index(FULL_WRITE, TAIL_WRITE)[:-3]
        check = read_index(1, 42, 2)[:-2]

        def measure(raw):
            return report.measure("B-write", events(), index_rows(raw, "dp", -1) + tail())

        self.assertEqual(measure(prepare + commit + check)["periodic"]["index_writes"], 2)
        idle = prepare + commit + [locate(1), POSITION, TEST_READY, *POLL_QUERIES]
        self.assertEqual(measure(idle)["periodic"]["index_writes"], 2)
        self.assertIsNone(measure(idle)["periodic"]["dp_end"])
        busy = [TEST_READY, POSITION, locate(1), POSITION, *idle]
        for prefix in ([], [TEST_READY, *POLL_QUERIES]):
            self.assertEqual(measure(prefix + busy)["periodic"]["index_writes"], 2)
            with self.assertRaises(ValueError):
                measure(prefix + busy[:3] + busy[4:])
        for broken in (idle[:-1], idle + [POSITION], idle + [TEST_READY, *POLL_QUERIES]):
            with self.assertRaises(ValueError):
                measure(broken)
        for i in (0, 1, len(check)):
            for extra in (locate(1, 42), POSITION, MODE_DEVICE):
                with self.subTest(at=i, extra=extra), self.assertRaises(ValueError):
                    measure(commit + check[:i] + [extra] + check[i:])
        for extra in (POSITION, MODE_DEVICE):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                measure(prepare + [extra] + commit + check)

    def test_periodic_end_measures_both_dp_flushes_with_direct_vcr_on_either_side(self):
        def flush(phase, start, end):
            raw = [LEADING_MARK, bytes.fromhex("0a0000004000"), TRAILING_MARK,
                   POSITION, SYNC, VCR, *WRITE_VCI, POSITION, *VCI, *end, FULL_STATUS]
            return [cmd(start+i, c, phase, ms="120" if c == locate(1) else "500")
                    for i, c in enumerate(raw)]

        first = flush("firstdp", -40, [VCR, locate(1), POSITION])
        second = flush("dp", -20, [locate(1), POSITION, VCR])
        dp, ip = full_pair()
        data = report.measure("A1", events(), first + second + dp + ip + tail())
        for name, late in (("first_periodic", False), ("periodic", True)):
            self.assertEqual(data[name]["dp_end"], dict(vcr_after_position=late,
                             locate_s=0.12, from_vci_readback_s=4.0))
        for broken in (second[:-1], second[:-2] + second[-1:], second[:11] + second[12:]):
            self.assertIsNone(report.measure("A1", events(), broken + dp + ip + tail())
                              ["periodic"]["dp_end"])
        for broken in (second[1:], second[:2] + second[4:], [second[5]]):
            with self.assertRaises(ValueError):
                report.measure("A1", events(), broken + dp + ip + tail())

        keys = cmd(-6, bytes.fromhex("5e000000000000040000"), "dp")
        holder = cmd(-5, bytes.fromhex("5e010000000000040000"), "dp")
        for guard in ([keys], [holder], [dict(holder, offset_s="-6"), dict(keys, offset_s="-5")],
                      [keys, holder, dict(keys, offset_s="-4")]):
            sample = second[:-1] + guard + dp + ip + tail()
            self.assertIsNone(report.measure("A1", events(), sample)["periodic"]["dp_end"])
        paired = second[:-1] + [keys, holder, cmd(-4, FULL_STATUS, "dp")] + dp + ip + tail()
        self.assertTrue(report.measure("A1", events(), paired)["periodic"]["dp_end"]["vcr_after_position"])
        for guard in ([keys], [holder], [dict(holder, offset_s="-6"), dict(keys, offset_s="-5")]):
            sample = first[:-1] + [dict(row, phase="firstdp") for row in guard] + dp + ip + tail()
            self.assertIsNone(report.measure("A1", events(), sample)["first_periodic"]["dp_end"])
        sample = first[:-1] + [dict(row, phase="firstdp") for row in (keys, holder)] + dp + ip + tail()
        self.assertFalse(report.measure("A1", events(), sample)["first_periodic"]["dp_end"]["vcr_after_position"])

    def test_periodic_commands_cannot_run_into_client_return_window(self):
        for phase in ("firstdp", "dp"):
            capture = dict(clock=[1, 2, 3], stages={"all": {"total": 3, "s": 10.25},
                           phase: {"total": 1}, "unload": {"total": 2, "s": 4.25}},
                           **{"return": 10.25})
            with self.assertRaises(ValueError):
                report.measure("B-write", events(), [cmd(-.2, FULL_STATUS, phase)] + tail(), capture)

    def test_reject_wrong_task_order_or_missing_receipt(self):
        bad = events()
        bad[-2]['response']['operation'] = 'wrong'
        for trace, issued in [(bad,tail()),(events()[:-1],tail()),(events(),tail()[:1]),
                              (events(),[cmd(8, UNLOAD),tail()[1]])]:
            with self.assertRaises((KeyError,ValueError)):
                report.measure('B-read',trace,issued)

    def test_move_must_finish_by_first_success_and_success_cannot_regress(self):
        stages = dict(all=dict(total=2, s=10.25), unload=dict(total=2, s=4.25))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        trace = events()
        trace[-3]["response"] = trace[-2]["response"]
        with self.assertRaises(ValueError):
            report.measure("B-read", trace, tail(), capture)
        trace[-4]["start_ns"] = 5500000000
        trace[-3]["start_ns"] = 8250000000  # 首次成功响应恰在 MOVE 完成时返回。
        self.assertEqual(report.measure("B-read", trace, tail(), capture)["move_s"], .5)
        for status in ("queued", "running"):
            retry = dict(trace[2], start_ns=8600000000, response=dict(trace[2]["response"], status=status))
            with self.subTest(status=status), self.assertRaises(ValueError):
                report.measure("B-read", trace[:-2] + [retry] + trace[-2:], tail(), capture)
        late = [tail()[0], dict(tail()[1], offset_s="9")]
        with self.assertRaises(ValueError):
            report.measure("B-read", events(), late, capture)

    def test_reject_truncated_and_unaligned_multi_host_capture(self):
        issued = tail()
        issued[1]["node"] = "other"
        with self.assertRaises(ValueError):
            report.measure("B-read", events(), issued)
        capture = dict(clock=[1, 2, 3], stages={"all":{"total":2,"s":10.25},"unload":{"total":2,"s":4.25}}, **{"return":10.25})
        self.assertEqual(report.measure("B-read", events(), issued, capture)["move_s"], 0.5)
        capture["stages"]["all"]["total"] = 3
        with self.assertRaises(ValueError):
            report.measure("B-read", events(), issued, capture)

    def test_reject_bad_device_or_client_evidence(self):
        failed = dict(cmd(2, locate(0, 2)), status="SAM_STAT_CHECK_CONDITION")
        for row in (failed, cmd(1,b'\x92'),dict(cmd(2,SYNC),source='bg'),dict(cmd(3,SYNC),source='other')):
            with self.assertRaises(ValueError):
                report.measure("B-read", events(), [row]+tail())
        bad = events()
        bad[1]["elapsed_s"] = 100
        with self.assertRaises(ValueError):
            report.measure("B-write",bad,tail())

    def test_joint_home_separates_dp_and_ip_commit_from_later_barriers(self):
        dp, ip = full_pair()
        for role in ("A1", "A3"):
            result = report.measure(role, events(), dp + ip + tail())
            self.assertIsNone(result["periodic"])
            joint = result["forced"]["joint"]
            self.assertEqual(joint["dp_write_to_barrier_s"], 1)
            self.assertEqual(joint["between_s"], 1)
            self.assertEqual(joint["ip_write_to_barrier_s"], 1)
            self.assertEqual(joint["after_vci"]["barrier_partitions"], [])
            self.assertEqual(joint["after_vci"]["path"], [0])
            checks = [cmd(t, raw, "ip", ms="50") for t, raw in (
                (5.5, locate(1)), (5.55, SYNC), (5.6, locate(0)), (5.65, SYNC),
                (5.7, locate(0, 4)), (5.75, locate(1, 67)), (5.8, VCR))]
            checks.insert(4, cmd(5.7, bytes.fromhex("1101ffffff00"), "ip", ms="0"))
            repeated = report.measure(role, events(), dp + ip + checks + tail())
            joint = repeated["forced"]["joint"]
            self.assertEqual(joint["ip_write_to_barrier_s"], 1)
            self.assertEqual(joint["after_vci"], {
                "path": [0, 1, 0, 1], "barrier_partitions": [1, 0],
                "until_unload_s": 1, "crossing_s": .15, "same_partition_s": .05, "eod_space_s": 0,
            })

    def test_joint_multi_record_timing_starts_at_each_first_write(self):
        dp = [locate(1), POSITION, LEADING_MARK, FULL_WRITE, TAIL_WRITE, TRAILING_MARK,
              POSITION, SYNC, POSITION]
        ip = [locate(0, 4), POSITION, LEADING_MARK, FULL_WRITE, FULL_WRITE, TAIL_WRITE,
              TRAILING_MARK, POSITION, SYNC, POSITION, VCR, *WRITE_VCI, POSITION, *VCI, VCR]
        verify = read_index(0, 4, 3) + read_index(1, 42, 2) + [VCR, POSITION, VCR]

        def measure(role, data=dp, index=ip, reads=verify):
            rows = index_rows(data, "forced_dp") + index_rows(index + reads, start=1)
            return report.measure(role, events(), rows + tail())["forced"]

        for role in ("A1", "A3"):
            forced = measure(role)
            self.assertEqual(forced["index_writes"], 5)
            joint = forced["joint"]
            self.assertEqual(joint["dp_write_to_barrier_s"], .03625)
            self.assertEqual(joint["ip_write_to_barrier_s"], .0440625)
            self.assertEqual(joint["between_s"], .96375)
            self.assertEqual(joint["dp_readback"]["opening_block"], 42)
            for field, segment in (("data", dp), ("index", ip)):
                for i, c in enumerate(segment):
                    if c == POSITION:
                        for extra in (POSITION, MODE_DEVICE):
                            with self.subTest(field=field, extra=extra, at=i), self.assertRaises(ValueError):
                                measure(role, **{field: segment[:i] + [extra] + segment[i:]})
                    if c in (FULL_WRITE, TAIL_WRITE, LEADING_MARK, TRAILING_MARK, SYNC, POSITION):
                        with self.subTest(field=field, missing=i), self.assertRaises(ValueError):
                            measure(role, **{field: segment[:i] + segment[i+1:]})
            for bad in ([], verify + verify, verify[:4] + verify[6:], verify[:4] + verify[2:],
                        verify[:-7] + verify[-5:], verify[:-7] + verify[-9:]):
                with self.subTest(size=len(bad)), self.assertRaises(ValueError):
                    measure(role, reads=bad)
            with self.assertRaises(ValueError):
                measure(role, data=dp[:3] + dp[4:], index=ip[:3] + ip[5:])
            for bad in ([locate(0, 4), *verify], [*verify, POSITION]):
                with self.assertRaises(ValueError):
                    measure(role, reads=bad)

    def test_joint_two_dp_positions_require_ip_mode_check_and_direct_barrier_vcr(self):
        # b115w131、b83w119 的真实命令顺序，索引扩展为两条记录。
        dp = [locate(1), POSITION, POSITION, LEADING_MARK, FULL_WRITE, TAIL_WRITE,
              TRAILING_MARK, POSITION, SYNC, POSITION]
        ip = [locate(0, 4), MODE_DEVICE, POSITION, LEADING_MARK, FULL_WRITE, TAIL_WRITE,
              TRAILING_MARK, POSITION, SYNC, VCR, *WRITE_VCI, POSITION, *VCI]
        old = [VCR, locate(1, 2), report.LABEL_READ, locate(0, 2), report.LABEL_READ,
               *read_index(0, 4, 1), VCR]
        for role in ("A1", "A3"):
            before = dp + old if role == "A1" else [TEST_READY, TEST_READY, *dp]
            after = [VCR] if role == "A1" else [locate(0, 2), report.LABEL_READ]
            after += read_index(0, 4, 2)
            if role == "A3":
                after += [locate(1, 2), report.LABEL_READ]
            after += read_index(1, 42, 2) + [VCR, POSITION, VCR]

            def measure(data, index, reads=after):
                rows = index_rows(data, "forced_dp") + index_rows(index + reads, start=1)
                return report.measure(role, events(), rows + tail())["forced"]["joint"]

            with self.subTest(role=role):
                self.assertEqual(measure(before, ip)["dp_readback"]["opening_block"], 42)
            if role == "A3":
                for part in (0, 1):
                    label = after.index(locate(part, 2))
                    with self.subTest(missing_label=part), self.assertRaises(ValueError):
                        measure(before, ip, after[:label] + after[label+2:])
            start = before.index(LEADING_MARK)
            for bad in (before[:start-1]+before[start:], before[:start]+[POSITION]+before[start:]):
                with self.assertRaises(ValueError):
                    measure(bad, ip)
            for bad in (ip[:1]+ip[2:], ip[:9]+[POSITION]+ip[9:]):
                with self.assertRaises(ValueError):
                    measure(before, bad)

    def test_writer_multi_record_old_ip_is_independent_of_the_new_ip(self):
        dp = [locate(1), POSITION, LEADING_MARK, FULL_WRITE, TAIL_WRITE, TRAILING_MARK,
              POSITION, SYNC, POSITION, VCR, locate(1, 2), report.LABEL_READ, locate(0, 2),
              report.LABEL_READ, *read_index(0, 4, 3), VCR]
        ip = [locate(0, 4), POSITION, LEADING_MARK, FULL_WRITE, FULL_WRITE, TRAILING_MARK,
              POSITION, SYNC, POSITION, VCR, *WRITE_VCI, POSITION, *VCI, VCR,
              *read_index(0, 4, 2), *read_index(1, 42, 2), VCR, POSITION, VCR]
        old = index_rows(dp, "forced_dp")
        new = index_rows(ip, start=1)
        last = ip.index(INDEX_READ) + 4
        new[last]["status"] = GOOD  # 新 IP 的末记录恰好填满 512 KiB。
        result = report.measure("A1", events(), old + new + tail())["forced"]["joint"]
        self.assertEqual(result["writer_crossings"], 2)
        self.assertIsNotNone(result["old_ip_check_s"])
        for rows, index in ((old, dp.index(INDEX_READ)+2), (new, last)):
            rows[index]["status"] = CHECK
            with self.subTest(index=index), self.assertRaises(ValueError):
                report.measure("A1", events(), old + new + tail())
            rows[index]["status"] = GOOD

    def test_joint_compares_the_same_verified_index_window_with_and_without_label(self):
        dp, ip = full_pair()
        records = [POSITION] + [INDEX_READ, POSITION] * 3
        prefix = [locate(0, 4), *records, locate(0), POSITION]
        suffix = [locate(1, 42), *records, locate(1), POSITION, VCR]

        def readback(route, missing_mark=None):
            steps = []
            for i, raw in enumerate(route):
                row = cmd(5.5 + .01 * i, raw, "ip", ms="10")
                if raw in (INDEX_READ, report.LABEL_READ) and i != missing_mark:
                    row["status"] = CHECK
                steps.append(row)
            result = report.measure("A3", events(), dp + ip + steps + tail())
            return result["forced"]["joint"]["dp_readback"]

        direct = readback(prefix + suffix)
        self.assertFalse(direct["via_label"])
        self.assertEqual(direct["to_position_s"], .1)
        labeled = readback(prefix + [locate(1, 2), report.LABEL_READ, FULL_STATUS] + suffix)
        self.assertTrue(labeled["via_label"])
        self.assertEqual(labeled["to_position_s"], .13)
        self.assertEqual(labeled["locate_s"], .03)
        self.assertEqual(labeled["opening_block"], 42)
        for part in (0, len(prefix)):
            for mark in (2, 6):
                self.assertIsNone(readback(prefix + suffix, missing_mark=part + mark))
        self.assertIsNone(readback(prefix + suffix[:-2]))
        self.assertIsNone(readback(prefix + [locate(1, 2)] + suffix))
        self.assertIsNone(readback(prefix + suffix + prefix + suffix))

    def test_joint_compares_exit_from_last_dp_position_through_unload_completion(self):
        dp, ip = full_pair()

        def exit_leg(route, mark=CHECK):
            steps = [cmd(5.5 + i * .03125, raw, "ip", ms="31.25")
                     for i, raw in enumerate(route)]
            if route[-1] == INDEX_READ:
                steps[-1]["status"] = mark
            result = report.measure("A3", events(), dp + ip + steps + tail())
            return result["forced"]["joint"]["dp_exit"]

        anchor = [locate(1), POSITION]
        from_dp = exit_leg(anchor + [VCR, FULL_STATUS, POSITION, VCR])
        self.assertEqual(from_dp, {"unload_partition": 1, "until_unloaded_s": .9375})
        via_ip = [locate(0), POSITION, report.BACK_ONE_FILEMARK, POSITION,
                  report.BACK_ONE_FILEMARK, POSITION, locate(0, 5), INDEX_READ, INDEX_READ]
        from_ip = exit_leg(anchor + via_ip)
        self.assertEqual(from_ip, {"unload_partition": 0, "until_unloaded_s": .9375})
        self.assertIsNone(exit_leg(anchor + via_ip, mark=GOOD))
        self.assertIsNone(exit_leg(via_ip))
        self.assertIsNone(exit_leg(anchor + via_ip[:-1]))
        self.assertIsNone(exit_leg(anchor + [VCR, POSITION, SYNC, VCR]))

    def test_a3_reports_final_dp_recheck_only_after_original_position_and_before_vcr(self):
        dp, ip = full_pair()
        space = bytes.fromhex("110300000000")
        anchor = [locate(1), POSITION, VCR]
        current = [POSITION, FULL_STATUS, space, FULL_STATUS, POSITION, FULL_STATUS, VCR]

        def measure(checks, start=anchor, role="A3"):
            rows = [cmd(5.5+i/32, c, "ip", ms="31.25") for i, c in enumerate(start + checks)]
            return report.measure(role, events(), dp + ip + rows + tail())["forced"]

        checked = measure(current)
        self.assertTrue(checked["final_dp_eod_recheck"])
        self.assertEqual(checked["joint"]["dp_exit"], {"unload_partition": 1, "until_unloaded_s": .75})
        self.assertEqual(checked["joint"]["after_vci"]["eod_space_s"], .03125)
        self.assertFalse(measure([POSITION, VCR])["final_dp_eod_recheck"])
        with self.assertRaises(ValueError):
            measure(current, role="A1")
        for start in ([], [locate(0), POSITION, VCR], anchor[:-1], [locate(1), VCR]):
            with self.subTest(start=start), self.assertRaises(ValueError):
                measure(current, start)
        for wrong in (current[1:], current[:-1], [POSITION, space, VCR], [space, POSITION, POSITION, VCR],
                      [POSITION, POSITION, VCR], [VCR, POSITION], [POSITION], [POSITION, VCR, POSITION],
                      [POSITION, VCR, space, POSITION], [POSITION, space, space, POSITION, VCR],
                      [space, *current], [POSITION, space, POSITION, VCR, TEST_READY]):
            with self.subTest(wrong=wrong), self.assertRaises(ValueError):
                measure(wrong)

    def test_writer_rechecks_listed_vcr_only_after_direct_samples_on_two_crossings(self):
        listed = bytes.fromhex("8c000000000000000007000002000000")
        dp, ip = full_pair()
        ip = ip[:-4] + [cmd(3.5+i/4, c, "ip", ms="100")
                        for i, c in enumerate([*WRITE_VCI, POSITION, *VCI])]
        records = [INDEX_READ, POSITION] * 3
        old = [POSITION, VCR, locate(1, 2), report.LABEL_READ, locate(0, 2),
               report.LABEL_READ, locate(0, 4), POSITION, *records, locate(0), POSITION, listed]
        end = [locate(1), POSITION, listed, report.SPACE_EOD, POSITION]
        post = [VCR, locate(0, 4), POSITION, *records, locate(0), POSITION,
                locate(1, 41), POSITION, *records, *end]
        dp[-1]["duration_ms"] = "10"

        def batch(at, raw, phase):
            rows = [cmd(at + i/64, c, phase, ms="10") for i,c in enumerate(raw)]
            for r in rows:
                if r["cdb_hex"] == INDEX_READ.hex():
                    r["status"] = CHECK
            return rows

        def run(before, after=post, *, early=False, period=(), extra=()):
            rows = batch(-2, period, "dp") + list(extra) + batch(-1, before, "forced_dp") + dp + batch(.52, old, "forced_dp")
            rows.sort(key=lambda row: float(row["offset_s"]))
            if early:
                wrong = [dict(row) for row in ip]
                wrong[-1]["cdb_hex"] = VCR.hex()
                after = [VCI[1], *after[1:]]
                return report.measure("A1", events(), rows + wrong + batch(5.5, after, "ip") + tail())
            return report.measure("A1", events(), rows + ip + batch(5.5, after, "ip") + tail())["forced"]

        before = [VCR, *end]
        result = run(before)
        self.assertEqual(result["listed_vcr_reads"], 3)
        with self.assertRaises(ValueError):
            run(before, early=True)
        with self.assertRaises(ValueError):
            run(before, after=[VCR, locate(0, 4), *end])
        self.assertEqual(result["joint"]["writer_crossings"], 2)
        self.assertEqual(result["joint"]["vcr_recheck_s"],
                         {"before_seal": .01, "before_ip": .01, "after_pair": .01})
        self.assertIsNotNone(result["joint"]["dp_readback"])
        self.assertIsNotNone(result["joint"]["dp_exit"])
        period = [LEADING_MARK, bytes.fromhex("0a0000004000"), TRAILING_MARK, POSITION,
                  SYNC, VCR, *WRITE_VCI, POSITION, *VCI, VCR, locate(1), POSITION, FULL_STATUS]
        original = [locate(1, 21), POSITION, *records]
        initial = [*original, locate(1), POSITION]
        history = [locate(1, 15), INDEX_READ, INDEX_READ, locate(1), POSITION]
        admission = [TEST_READY, listed, *VCI, *initial, *history, *original, *end]
        fresh = run(admission, period=period)
        self.assertEqual(fresh["listed_vcr_reads"], 4)
        self.assertEqual(fresh["joint"]["writer_crossings"], 2)
        self.assertEqual(fresh["joint"]["vcr_recheck_s"]["admission"], .01)
        for incomplete in ([], period[:-1], period[:-4] + period[-3:],
                           period[:-4] + [locate(1), POSITION, VCR, FULL_STATUS]):
            with self.assertRaises(ValueError):
                run(admission, period=incomplete)
        for injected in (locate(1), bytes.fromhex("0a0000004000")):
            for at in (-1.5, -1.790):
                with self.assertRaises(ValueError):
                    run(admission, period=period, extra=[cmd(at, injected, 'hot', ms="1")])
        for invalid in ([listed, *end], [listed, *reversed(VCI), *initial, *history, *original, *end],
                        [locate(1), listed, *VCI, *initial, *history, *original, *end],
                        [listed, *VCI, *original, *end],
                        [listed, *VCI, *initial, *history, locate(1, 16), *original[1:], *end],
                        [TEST_READY, listed, *VCI, *end],
                        [TEST_READY, listed, *VCI, *initial, *history, *original[:-2], *end],
                        [TEST_READY, listed, *VCI, *initial, *history, *original, locate(1, 2), *end]):
            with self.assertRaises(ValueError):
                run(invalid, period=period)
        for bad in ([listed, *end], [VCR, locate(0), *end], [VCR, *end[:2], VCR, *end[3:]]):
            with self.assertRaises(ValueError):
                run(bad)
        with self.assertRaises(ValueError):
            run(before, [*post[:1], locate(1), *post[1:]])

    def test_writer_admission_reads_match_the_periodic_tail_and_fit_both_marks(self):
        listed = report.LIST_VCR
        end = [listed, report.SPACE_EOD, POSITION]
        dp, ip = full_pair()
        dp[-1]["duration_ms"] = "10"
        old = [POSITION, VCR, locate(1, 2), report.LABEL_READ, locate(0, 2), report.LABEL_READ,
               *read_index(0, 4, 1), listed]
        new = [*WRITE_VCI, POSITION, *VCI, VCR, *read_index(0, 4, 1), *read_index(1, 41, 1), *end]

        history = [locate(1, 15), INDEX_READ, INDEX_READ, locate(1), POSITION]

        def measure(last_write, status, block=21, history=history, initial=listed, pair=VCI, records=2,
                    without_space=False, periodic_block=None):
            period = periodic_index(*([FULL_WRITE] * (records-1)), last_write)
            if periodic_block is not None:
                period = period[:-3] + read_index(1, periodic_block, records)[:-2]
            original = read_index(1, block, records)
            admission = [TEST_READY, initial, *pair, *original, *history, *original, *end]
            before = index_rows(admission, "forced_dp", -1)
            for i, c in enumerate(admission):
                if c == locate(1, block):
                    before[i+2+2*records]["status"] = status
            rows = (index_rows(period, "dp", -2) + before + dp + index_rows(old, "forced_dp", .52)
                    + ip[:-4] + index_rows(new, start=3.5) + tail())
            if without_space:
                rows = [row for row in rows if row["cdb_hex"] != report.SPACE_EOD.hex()]
                for row in rows:
                    if row["cdb_hex"] == listed.hex():
                        row["cdb_hex"] = VCR.hex()
            return report.measure("A1", events(), rows)["forced"]["joint"]

        for write, valid, wrong in ((FULL_WRITE, GOOD, CHECK), (TAIL_WRITE, CHECK, GOOD)):
            self.assertIn("admission", measure(write, valid, 2**32-5)["vcr_recheck_s"])
            for records in (1, 2):
                with self.subTest(write=write, records=records):
                    self.assertIn("admission", measure(write, valid, records=records)["vcr_recheck_s"])
                    with self.assertRaises(ValueError):
                        measure(write, wrong, records=records)
        for block in (2**32-4, 2**32-3):
            with self.subTest(block=block), self.assertRaises(ValueError):
                measure(TAIL_WRITE, CHECK, block)
        # 历史构造直接定位首条数据记录，读至尾标记。整条链结束后回查 DP EOD。
        earlier = [locate(1, 10), INDEX_READ, INDEX_READ]
        for sample in (listed, VCR):
            with self.subTest(initial=sample), self.assertRaises(ValueError):
                measure(TAIL_WRITE, CHECK, history=[], initial=sample)
        self.assertNotIn("admission", measure(TAIL_WRITE, CHECK, history=history, initial=VCR)["vcr_recheck_s"])
        # 两次准入均指向 21，周期实读的起始标记也必须与之相同。
        for records in (1, 2):
            with self.subTest(records=records):
                measure(TAIL_WRITE, CHECK, initial=VCR, records=records, periodic_block=21)
                with self.assertRaises(ValueError):
                    measure(TAIL_WRITE, CHECK, initial=VCR, records=records, periodic_block=22)
        with self.assertRaises(ValueError):
            measure(FULL_WRITE, CHECK, history=history, initial=VCR)
        with self.assertRaises(ValueError):
            measure(TAIL_WRITE, CHECK, initial=VCR, without_space=True)
        for status, block in ((GOOD, 21), (CHECK, 21), (GOOD, 2**32-4)):
            with self.subTest(status=status, block=block), self.assertRaises(ValueError):
                measure(FULL_WRITE, status, block, initial=VCR, pair=())
        for chain in (history, history[:3] + earlier + history[3:]):
            self.assertIn("admission", measure(TAIL_WRITE, CHECK, history=chain)["vcr_recheck_s"])
        for bad in ([POSITION], [POSITION, *history], [*history, POSITION], history[:-1],
                    history[:2] + history[3:], earlier + history, [locate(1, 22), *history[1:]],
                    [locate(1, 20), *history[1:]], history[:3] + [locate(1, 13), *history[1:]]):
            with self.subTest(history=bad), self.assertRaises(ValueError):
                measure(TAIL_WRITE, CHECK, history=bad)

    def test_writer_checks_old_ip_between_barrier_and_overwrite(self):
        dp, ip = full_pair()
        ip.append(cmd(5.5, locate(1, 41), "ip", ms="10"))
        # End the original DP phase at the second IP opening-mark seek.
        lane = [POSITION, VCR, locate(1, 2), report.LABEL_READ, locate(0, 2),
                report.LABEL_READ, locate(0, 4), POSITION] + [INDEX_READ, POSITION] * 3
        lane += [locate(0), POSITION, VCR]
        dp[-1]["duration_ms"] = "10"

        def measured(extra, role="A1"):
            pre = [cmd(.52 + .02 * i, c, "forced_dp", ms="10")
                   for i, c in enumerate(extra)]
            for row in pre:
                if bytes.fromhex(row["cdb_hex"]) == INDEX_READ:
                    row["status"] = CHECK
            return report.measure(role, events(), dp + pre + ip + tail())["forced"]["joint"]

        joint = measured(lane)
        self.assertEqual(joint["dp_write_to_barrier_s"], .51)
        self.assertEqual(joint["to_ip_label"]["elapsed_s"], .07)
        self.assertAlmostEqual(joint["old_ip_check_s"], .21)
        for i in (0, 2, 4, 6, 8, 14, 15, 16):
            with self.assertRaises(ValueError):
                measured(lane[:i] + lane[i+1:])
        with self.assertRaises(ValueError):
            measured(lane, "A3")

    def test_a1_times_both_label_locates_through_the_ip_label_read(self):
        dp, ip = full_pair()
        via = [locate(1, 2), report.LABEL_READ]
        to_ip = [locate(0, 2), FULL_STATUS, report.LABEL_READ, locate(0, 4)]
        anchor = [locate(1, 32), INDEX_READ, INDEX_READ]

        def window(path):
            steps = [cmd(-1.5 + i * .0625, raw, "forced_dp", ms="31.25")
                     for i, raw in enumerate(path)]
            if len(path) >= 3 and path[:3] == anchor:
                steps[2]["status"] = CHECK
            return report.measure("A1", events(), steps + dp + ip + tail())["forced"]["joint"]["to_ip_label"]

        self.assertEqual(window(anchor + via + to_ip), {
            "via_dp_label": True, "elapsed_s": .28125,
            "dp_locate_s": .03125, "ip_locate_s": .03125,
        })
        self.assertEqual(window(anchor + to_ip), {
            "via_dp_label": False, "elapsed_s": .15625,
            "dp_locate_s": None, "ip_locate_s": .03125,
        })
        for wrong in (to_ip, anchor + via[:1] + to_ip, anchor + via + to_ip[:-1],
                      anchor + via + to_ip[1:], anchor + via + to_ip + anchor + to_ip,
                      [locate(0, 32), INDEX_READ, INDEX_READ] + to_ip):
            self.assertIsNone(window(wrong))

    def test_a1_rechecks_current_dp_eod_only_at_verified_boundaries(self):
        local = bytes.fromhex("110300000000")
        prefix = [locate(1), POSITION, VCR, local, POSITION]
        suffix = [locate(1), POSITION, VCR, local, POSITION]

        def run(before=prefix, after=suffix, scenario="A1"):
            dp, ip = full_pair()
            lead = [cmd(-1+i*.03125, raw, "forced_dp", ms="31.25") for i, raw in enumerate(before)]
            finish = [cmd(5.5+i*.03125, raw, "ip", ms="31.25") for i, raw in enumerate(after)]
            return report.measure(scenario, events(), lead + dp + ip + finish + tail())["forced"]

        result = run()
        self.assertEqual(result["eod_spaces"], 2)
        self.assertEqual(result["eod_space_s"], .0625)
        self.assertEqual(result["locates"], 4)
        self.assertEqual(result["positioning_s"], result["locate_s"] + .0625)
        self.assertEqual(result["joint"]["after_vci"]["eod_space_s"], .03125)
        self.assertEqual(result["joint"]["dp_exit"], {"unload_partition": 1, "until_unloaded_s": .84375})
        for wrong in (prefix[:-1], [locate(0), *prefix[1:]], prefix + [local, POSITION],
                      prefix[:3] + [bytes.fromhex("110300000100"), POSITION],
                      [locate(1), POSITION, local, POSITION]):
            with self.assertRaises(ValueError):
                run(before=wrong)
            with self.assertRaises(ValueError):
                run(after=wrong)
        with self.assertRaises(ValueError):
            run(scenario="A3")

    def test_joint_home_rejects_incomplete_or_reordered_marks_and_false_phases(self):
        dp, ip = full_pair()
        for part in (dp, ip):
            for mark in (1, 3):
                with self.subTest(phase=part[0]["phase"], mark=mark), self.assertRaises(ValueError):
                    report.measure("A3", events(), [c for c in dp + ip if c is not part[mark]] + tail())
        for op in (locate(1, 4), bytes.fromhex("010000000000"), bytes.fromhex("0a0000004000"),
                   bytes.fromhex("100000000200")):
            with self.subTest(op=op), self.assertRaises(ValueError):
                report.measure("A3", events(), dp + [ip[0], cmd(1.5, op, "ip", ms="0")] + ip[1:] + tail())
        wrong = [dict(c) for c in ip]
        wrong[3]["cdb_hex"], wrong[4]["cdb_hex"] = wrong[4]["cdb_hex"], wrong[3]["cdb_hex"]
        for broken in (wrong, [dict(c, phase="unload") for c in ip],
                       ip + [cmd(5.5, locate(1), "coldhead", ms="250"), cmd(5.75, SYNC, "ip", ms="250")],
                       [cmd(1, locate(1, 4), "ip")] + ip[1:]):
            with self.assertRaises(ValueError):
                report.measure("A3", events(), dp + broken + tail())
        with self.assertRaises(ValueError):
            report.measure("A3", events(), [dict(dp[0], cdb_hex=locate(0).hex())] + dp[1:] + ip + tail())

    def test_joint_home_accepts_split_pr_and_rejects_unknown_movements_after_vci(self):
        dp, ip = full_pair()
        pr = [cmd(5.5, bytes.fromhex("5e000000000000040000"), "ip", ms="250"),
              cmd(5.75, bytes.fromhex("5e010000000000040000"), "ip", ms="250")]
        result = report.measure("A3", events(), dp + ip + pr + tail())
        self.assertFalse(result["authorization"])
        for raw in (locate(2), bytes.fromhex("110100000100"), bytes.fromhex("010000000000"), bytes.fromhex("0a0000004000"),
                    bytes.fromhex("100000000100")):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                report.measure("A3", events(), dp + ip + [cmd(5.5, raw, "ip")] + tail())

    def test_joint_dp_read_only_preparation_is_included_but_not_in_commit_time(self):
        dp, ip = full_pair()
        for role, setup in (
            ("A1", [locate(1, 23), report.INDEX_READ, locate(1),
                    locate(0, 4), report.INDEX_READ, locate(0), locate(1)]),
            ("A3", [locate(1)]),
        ):
            prep = [cmd(-1.5 + i * .125, raw, "forced_dp", ms="125") for i, raw in enumerate(setup)]
            result = report.measure(role, events(), prep + dp + ip + tail())
            self.assertEqual(result["before_unload_s"], 7.5)
            self.assertEqual(result["forced"]["joint"]["dp_write_to_barrier_s"], 1)
        for raw in (SYNC, LEADING_MARK, locate(2), bytes.fromhex("010000000000"), WRITE_VCI[0]):
            with self.subTest(raw=raw), self.assertRaises(ValueError):
                report.measure("A1", events(), [cmd(-1, raw, "forced_dp")] + dp + ip + tail())

    def test_joint_dp_recognizes_only_a_complete_initial_status_poll(self):
        dp, ip = full_pair()
        def prep(queries):
            return [cmd(-1.5 + i * .03125, raw, "forced_dp", ms="31.25")
                    for i, raw in enumerate(queries)]

        poll = [TEST_READY, *POLL_QUERIES]
        guarded = [op for raw in poll for op in (FULL_STATUS, raw, FULL_STATUS)]
        result = report.measure("A3", events(), prep(guarded) + dp + ip + tail())
        self.assertEqual(result["before_unload_s"], 7.5)
        self.assertEqual(result["forced"]["joint"]["dp_write_to_barrier_s"], 1)
        for bad in (poll[1:], poll[:-1], poll + poll, [locate(1)] + poll,
                    poll[:3] + [SYNC] + poll[3:], poll[:2] + poll[:1:-1]):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                report.measure("A3", events(), prep(bad) + dp + ip + tail())
        with self.assertRaises(ValueError):
            report.measure("A3", events(), dp + ip + [
                cmd(5.5, raw, "ip", ms="0") for raw in poll] + tail())

    def test_nonjoint_home_rejects_earlier_phases_in_the_return_window(self):
        for role in ("A2", "B-read", "B-write"):
            ip = full_pair()[1] if role == "A2" else [cmd(1, TEST_READY, "ip")]
            stages = dict(all=dict(total=len(ip)+3, s=10.25), coldhead=dict(total=1),
                          ip=dict(total=len(ip), s=6), unload=dict(total=2, s=4.25))
            capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
            write = bytes.fromhex("0a0000004000")
            rows = [cmd(-1, write, "coldhead")] + ip + tail()
            self.assertEqual(report.measure(role, events(), rows, capture)["move_s"], .5)
            for at, raw in ((-.1, write), (.5, write), (5.5, UNLOAD), (7, WRITE_VCI[0])):
                hidden = cmd(at, raw, "coldhead")
                broken = sorted([hidden] + rows[1:], key=lambda r: float(r["offset_s"]))
                with self.subTest(role=role, at=at), self.assertRaises(ValueError):
                    report.measure(role, events(), broken, capture)
            with self.assertRaises(ValueError):
                report.measure(role, events(), [dict(rows[0], offset_s="-.1", source="bg")] + rows[1:], capture)
            probe = dict(rows[0], offset_s="-.1", source="bg", cdb_hex=report.DRIVE_INQUIRIES[0].hex())
            self.assertEqual(report.measure(role, events(), [probe] + rows[1:], capture)["move_s"], .5)
            with self.assertRaises(ValueError):
                report.measure(role, events(), ip + [cmd(5.5, write, "get")] + tail())
            with self.assertRaises(ValueError):
                report.measure(role, events(), [cmd(.5, write, "get")] + ip + tail())

    def test_nonjoint_phase_boundaries_match_unload_and_probe_status(self):
        for role in ("A2", "B-read", "B-write"):
            ip = full_pair()[1] if role == "A2" else [cmd(1, TEST_READY, "ip")]
            for bad in (ip + [dict(row, phase="ip") for row in tail()],
                        [dict(ip[0], phase="forced_dp")] + ip[1:] + tail(),
                        ip + [dict(cmd(5.5, report.DRIVE_INQUIRIES[0], "ip"),
                                   source="bg", status=CHECK)] + tail()):
                with self.subTest(role=role), self.assertRaises(ValueError):
                    report.measure(role, events(), bad)

    def test_clean_home_only_accepts_known_read_only_preparation(self):
        for role in ("B-read", "B-write"):
            prep = [cmd(1, TEST_READY, "ip"), cmd(2, locate(0, 2), "ip"),
                    dict(cmd(3, report.LABEL_READ, "ip"), status=CHECK)]
            self.assertEqual(report.measure(role, events(), prep + tail())["forced"]["locates"], 1)
            for raw in (bytes.fromhex("1b0000000100"), bytes.fromhex("80000000000000000000000000000000"),
                        SYNC, LEADING_MARK, WRITE_VCI[1], locate(2)):
                with self.subTest(role=role, raw=raw), self.assertRaises(ValueError):
                    report.measure(role, events(), prep + [cmd(4, raw, "ip")] + tail())

    def test_joint_refuses_hidden_motion_or_inconsistent_phase_order(self):
        dp, ip = full_pair()
        rows = dp + ip + tail()
        hidden = cmd(5.5, locate(1), "coldhead")
        for bad in ([hidden] + rows, dp + ip + [dict(hidden, source="bg")] + tail(),
                    rows[:-1] + [dict(rows[-1], phase="ip")],
                    dp + ip + [dict(hidden, source="bg", phase="ip",
                                    cdb_hex="120000006000", status=report.CHECK)] + tail()):
            with self.subTest(count=len(bad)), self.assertRaises(ValueError):
                report.measure("A3", events(), bad)

    def test_joint_stage_boundaries_match_client_and_device_even_at_equal_counts(self):
        dp, ip = full_pair()
        # Total capture 10.75 s, client 10.25 s. Home starts at 0.5 s.
        rows = [dict(cmd(.49, bytes.fromhex("120000006000"), "dp", ms="5"), source="bg")]
        rows += [dict(c, offset_s=str(float(c["offset_s"]) + 1)) for c in dp + ip + tail()]
        stages = dict(all=dict(total=len(rows), s=10.75), dp=dict(total=1, s=.5),
                      forced_dp=dict(total=len(dp), s=1.5), ip=dict(total=len(ip), s=5),
                      unload=dict(total=2, s=3.75))
        capture = dict(clock=[0, 0, 0], stages=stages, **{"return": 10.25})
        # 归槽前的独立定位可以早于 POST，首个写标记不能早于 POST。
        trace = events()
        trace[0]["elapsed_s"] = .1
        trace[1]["start_ns"] = 125_000_000
        self.assertIsNone(report.measure("A3", trace, rows, capture)["periodic"])
        with self.assertRaises(ValueError):
            report.measure("A3", events(), rows, capture)
        for broken in ([dict(rows[0], phase="forced_dp"), dict(rows[1], phase="dp")] + rows[2:],
                       [dict(rows[0], offset_s=".501")] + rows[1:],
                       [dict(rows[0], offset_s="NaN")] + rows[1:]):
            with self.assertRaises(ValueError):
                report.measure("A3", trace, broken, capture)
        stages["forced_dp"]["s"] += .25
        stages["ip"]["s"] -= .25
        with self.assertRaises(ValueError):
            report.measure("A3", trace, rows, capture)
