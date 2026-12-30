"""合成 SCSI 和客户端记录，不访问服务或设备。"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import tape_write_report as report
from test_tape_body_rate import commands


MIB = 1 << 20
POS = "34 00 00 00 00 00 00 00 00 00"
WRITE = "0a 01 00 00 10 00"
SYNC = "10 00 00 00 00 00"
SECOND = 10**9


def put(size, end=20 * SECOND, parts=1, key="test"):
    get = dict(key=key, bytes=size, version="v1", sha256="a" * 64)
    return dict(**get, get=get, parts=parts, status="ok", start_ns=0, end_ns=end)


def sample(root, label, seconds, blocks=32):
    start = 2
    end = start + seconds
    events = [(0, 1, POS)]
    for i in range(blocks):
        events.append((start + seconds * i / blocks, start + seconds * (i + 0.5) / blocks
                       if i + 1 < blocks else end, WRITE))
    events.extend([(end, end + 1, SYNC), (end + 1, end + 2, POS)])
    trace = label + ".trace"
    header = f"# entries-in-buffer/entries-written: {2*len(events)}/{2*len(events)}\n"
    (root / trace).write_text(header + "".join(commands(*events)))
    return dict(trace=trace, address="1:0:2:0", conditions="fixture-a", verified=True,
                record_bytes=512 * 1024)


def add_group_barrier(root, run, writes=128):
    path = root / run["trace"]
    lines = path.read_text().splitlines(keepends=True)
    lines[0] = lines[0].replace("518/518", "522/522")
    index = 3 + 2 * writes
    next_write = 2 + 10 * writes / 256
    lines[index:index] = commands((next_write - 0.019, next_write - 0.015, SYNC),
                                  (next_write - 0.015, next_write - 0.010, POS))
    path.write_text("".join(lines))


def experiment(root):
    rounds = []
    for i, seconds in enumerate((5, 10, 15)):
        managed = sample(root, f"m{i}", seconds)
        managed["clients"] = [put(256 * MIB, key=f"single256-{i}")]
        rounds.append(dict(workload="single256", before=sample(root, f"b{i}", 9),
                           managed=managed, after=sample(root, f"a{i}", 9)))
    return dict(environment="synthetic", drift_ppm=10000, pairs=rounds)


def example(root):
    data = experiment(root)
    for name, parts in (("single2g", [1]), ("multi", [1] * 8),
                        ("range", [8]), ("mixed", [1, 1, 1, 1, 4])):
        for i in range(3):
            managed = sample(root, f"{name}-m{i}", 10, 256)
            managed["clients"] = [
                put((2048 if name == "single2g" else 256 * n) * MIB, parts=n, key=f"{name}-{i}-{j}")
                for j, n in enumerate(parts)
            ]
            for client in managed["clients"]:
                client["queue_ns"] = 100_000_000
                if client["parts"] > 1:
                    client["part_windows"] = [
                        dict(offset=j * 256 * MIB, bytes=256 * MIB,
                             start_ns=100_000_000 + j * 1000, end_ns=SECOND)
                        for j in range(client["parts"])
                    ]
            managed["buffer_peak_bytes"] = 16 * MIB
            managed["copies"] = {"receive": {"necessary": dict(bytes=2048 * MIB, calls=256)}}
            data["pairs"].append(dict(workload=name, managed=managed,
                                      before=sample(root, f"{name}-b{i}", 9, 256),
                                      after=sample(root, f"{name}-a{i}", 9, 256)))
    data["small"] = []
    for size in (4096, 65536, 524288, MIB):
        clients = [dict(**put(size, SECOND, key=f"small-{size}-{n}"), queue_ns=0, admitted=True)
                   for n in range(19)]
        clients.append(dict(status="rejected", reason="queue_full", admitted=False, bytes=size,
                            start_ns=0, end_ns=1000, queue_ns=0))
        data["small"].append(dict(bytes=size, concurrency=20, hot=True, mix="burst",
                                  expected=20, clients=clients))
    return data


class WriteReport(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.data = experiment(self.root)

    def run_cli(self):
        path = self.root / "input.json"
        path.write_text(json.dumps(self.data))
        return subprocess.run([sys.executable, "-B", Path(__file__).with_name("tape_write_report.py"),
                               path], text=True, capture_output=True)

    def report(self):
        result = self.run_cli()
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_matched_windows_keep_gaps_and_separate_barrier_verification_and_put(self):
        out = self.report()
        self.assertEqual(out["environment"], "synthetic")
        self.assertIsNone(out["hardware_acceptance"])
        row = out["windows"]["single256"]
        self.assertEqual(row["valid"], 3)
        self.assertEqual(row["payload_bytes"], 805306368)
        self.assertAlmostEqual(row["body_MB_s"], 26.8435456)
        self.assertAlmostEqual(row["durable_MB_s"], 22.3696213333)
        self.assertAlmostEqual(row["client_MB_s"], 13.4217728)
        self.assertEqual(row["ratio"], 0.9)
        self.assertTrue(row["meets_90pct"])

    def test_put_timeline_separates_last_barrier_and_unaligned_clocks(self):
        row = self.report()["windows"]["single256"]["rounds"][0]
        timing = row["end_to_end"]
        self.assertEqual(timing["put_ns"], 20 * SECOND)
        self.assertEqual(timing["outside_body_ns"], 15 * SECOND)
        self.assertEqual(timing["before_write_plus_after_verify_ns"], 13 * SECOND)
        self.assertIsNone(timing["before_write_ns"])
        self.assertIsNone(timing["after_verify_ns"])
        self.assertIsNone(timing["after_write_ns"])
        self.assertEqual(timing["last_write_to_barrier_ns"], 0)
        self.assertEqual(timing["last_barrier_ns"], SECOND)
        self.assertEqual(timing["barrier_to_position_ns"], 0)
        self.assertEqual(timing["final_position_ns"], SECOND)
        self.assertEqual(timing["write_ns"] + timing["intra_group_gap_ns"], row["span_ns"])
        self.assertAlmostEqual(timing["put_MB_s"], 256 * MIB / 20e6)

    def test_clock_alignment_cold_move_and_put_tail(self):
        for pair in self.data["pairs"]:
            pair["managed"]["trace_clock"] = dict(client_minus_trace_ns=SECOND,
                                                  uncertainty_ns=0, move_start_ns=0)
        timing = self.report()["windows"]["single256"]["rounds"][0]["end_to_end"]
        self.assertEqual(timing["before_write_ns"], [3 * SECOND] * 2)
        self.assertEqual(timing["put_to_move_ns"], [SECOND] * 2)
        self.assertEqual(timing["move_to_write_ns"], 2 * SECOND)
        self.assertEqual(timing["after_write_ns"], [12 * SECOND] * 2)
        self.assertEqual(timing["after_verify_ns"], [10 * SECOND] * 2)

    def test_alignment_bounds_follow_queue_and_last_client_without_summing_waits(self):
        self.data = example(self.root)
        pair = next(p for p in self.data["pairs"] if p["workload"] == "multi")
        run = pair["managed"]
        run["trace_clock"] = dict(client_minus_trace_ns=-2 * SECOND, uncertainty_ns=SECOND)
        run["clients"][-1]["end_ns"] += SECOND
        timing = self.report()["windows"]["multi"]["rounds"][0]["end_to_end"]
        self.assertEqual(timing["put_ns"], 21 * SECOND)
        self.assertEqual(timing["before_write_ns"], [SECOND // 10, SECOND])
        self.assertEqual(timing["after_verify_ns"], [8 * SECOND, 10 * SECOND])
        self.assertIsNone(timing["move_to_write_ns"])

    def test_incompatible_clock_cannot_confirm_before_verification(self):
        self.data["pairs"][0]["managed"]["trace_clock"] = dict(
            client_minus_trace_ns=11 * SECOND + 1, uncertainty_ns=0)
        result = self.report()["windows"]["single256"]
        self.assertEqual(result["valid"], 2)
        self.assertFalse(result["meets_90pct"])
        self.assertIn("时钟", result["invalid"][0]["reason"])

    def test_mixed_put_tracks_last_ack_and_slowest_request_separately(self):
        self.data = example(self.root)
        run = next(p["managed"] for p in self.data["pairs"] if p["workload"] == "mixed")
        run["clients"][0]["end_ns"] = 21 * SECOND
        run["clients"][1].update(start_ns=3 * SECOND, end_ns=22 * SECOND)
        result = self.report()["windows"]["mixed"]
        timing = result["rounds"][0]["end_to_end"]
        self.assertEqual(timing["put_ns"], 22 * SECOND)
        self.assertEqual(timing["files"][1]["duration_ns"], 19 * SECOND)
        self.assertEqual(timing["files"][1]["ack_offset_ns"], 22 * SECOND)
        self.assertEqual(timing["files"][0]["duration_ns"], 21 * SECOND)
        self.assertEqual(timing["files"][-1]["parts"], 4)
        self.assertEqual(timing["files"][-1]["queue_ns"], SECOND // 10)
        self.assertEqual(result["client_ns"], 62 * SECOND)
        self.assertAlmostEqual(result["body_share"], 30 / 62)

    def test_late_range_supply_rejects_otherwise_possible_clock(self):
        self.data = example(self.root)
        run = next(p["managed"] for p in self.data["pairs"] if p["workload"] == "range")
        run["clients"][0]["part_windows"][-1].update(start_ns=11 * SECOND, end_ns=12 * SECOND)
        run["trace_clock"] = dict(client_minus_trace_ns=0, uncertainty_ns=0)
        result = self.report()["windows"]["range"]
        self.assertFalse(result["meets_90pct"])
        self.assertIn("时钟", result["invalid"][0]["reason"])

    def test_invalid_calibration_never_creates_exact_timings(self):
        for clock in (False, {}, dict(client_minus_trace_ns=True, uncertainty_ns=0),
                      dict(client_minus_trace_ns=0, uncertainty_ns=-1)):
            with self.subTest(clock=clock):
                self.data["pairs"][0]["managed"]["trace_clock"] = clock
                self.assertEqual(self.report()["windows"]["single256"]["valid"], 2)

    def test_known_clock_failure_survives_missing_control(self):
        pair = self.data["pairs"][0]
        del pair["before"]["trace"]
        pair["managed"]["trace_clock"] = dict(client_minus_trace_ns=12 * SECOND,
                                              uncertainty_ns=0)
        result = self.report()["windows"]["single256"]
        self.assertFalse(result["meets_90pct"])
        self.assertIn("时钟", result["invalid"][0]["reason"])

    def test_setup_totals_use_only_commands_before_first_write(self):
        path = self.root / "m0.trace"
        lines = path.read_text().splitlines(keepends=True)
        lines[0] = lines[0].replace("70/70", "74/74")
        locate = "92 " + " ".join(["00"] * 15)
        lines[3:3] = commands((1, 1.6, locate), (1.6, 1.9, POS))
        path.write_text("".join(lines))
        row = self.report()["windows"]["single256"]["rounds"][0]
        setup = row["end_to_end"]["trace_before_write"]
        self.assertEqual(setup["92"], dict(count=1, ns=600_000_000))
        self.assertEqual(setup["34"], dict(count=2, ns=1_300_000_000))
        self.assertNotIn("0a", setup)
        self.assertEqual(row["position"], 3)

    def test_clock_failure_survives_incomplete_success_evidence(self):
        run = self.data["pairs"][0]["managed"]
        run["trace_clock"] = dict(client_minus_trace_ns=11 * SECOND + 1, uncertainty_ns=0)
        client = run["clients"][0]
        for key in ("get", "key", "parts", "bytes"):
            with self.subTest(key=key):
                old = client.pop(key)
                result = self.report()["windows"]["single256"]
                client[key] = old
                self.assertFalse(result["meets_90pct"])
                self.assertIn("时钟", result["invalid"][0]["reason"])

    def test_event_error_bounds_allow_clock_drift(self):
        run = self.data["pairs"][0]["managed"]
        run["trace_clock"] = dict(client_minus_trace_ns=0, uncertainty_ns=10**6)
        run["clients"][0].update(queue_ns=2 * SECOND, end_ns=9 * SECOND)
        timing = self.report()["windows"]["single256"]["rounds"][0]["end_to_end"]
        self.assertEqual(timing["before_write_ns"], [2 * SECOND, 2 * SECOND + 10**6])
        self.assertEqual(timing["after_verify_ns"], [0, 10**6])

    def test_move_duration_only_needs_the_trace_clock(self):
        run = self.data["pairs"][0]["managed"]
        run["trace_clock"] = dict(move_start_ns=SECOND)
        result = self.report()["windows"]["single256"]
        self.assertEqual(result["valid"], 3)
        timing = result["rounds"][0]["end_to_end"]
        self.assertEqual(timing["move_to_write_ns"], SECOND)
        self.assertIsNone(timing["put_to_move_ns"])
        self.assertIsNone(timing["before_write_ns"])

    def test_partial_clients_cannot_hide_early_success_on_calibrated_clock(self):
        for workload, key in (("single256", "start_ns"), ("multi", "end_ns")):
            with self.subTest(workload=workload):
                self.data = example(self.root)
                run = next(p["managed"] for p in self.data["pairs"] if p["workload"] == workload)
                run["trace_clock"] = dict(client_minus_trace_ns=12 * SECOND, uncertainty_ns=0)
                del run["clients"][-1][key]
                result = self.report()["windows"][workload]
                self.assertFalse(result["meets_90pct"])
                self.assertIn("时钟", result["invalid"][0]["reason"])

    def test_drift_within_bounds_does_not_prove_early_success(self):
        run = self.data["pairs"][0]["managed"]
        run["trace_clock"] = dict(client_minus_trace_ns=0, uncertainty_ns=10**6)
        client = run["clients"][0]
        client["queue_ns"] = 2 * SECOND + 10**6 + 1
        self.assertFalse(self.report()["windows"]["single256"]["meets_90pct"])
        client.update(queue_ns=2 * SECOND + 100_000, end_ns=9 * SECOND - 100_000)
        self.assertEqual(self.report()["windows"]["single256"]["valid"], 3)
        client["end_ns"] = 9 * SECOND - 10**6 - 1
        self.assertFalse(self.report()["windows"]["single256"]["meets_90pct"])

    def test_group_barrier_and_wait_stay_inside_body_window(self):
        path = self.root / "m0.trace"
        data = path.read_text().splitlines(keepends=True)
        data[0] = data[0].replace("70/70", "74/74")
        data[35:35] = commands((4.43, 4.46, SYNC), (4.46, 4.48, POS))
        path.write_text("".join(data))
        row = self.report()["windows"]["single256"]
        self.assertTrue(row["meets_90pct"])
        first = row["rounds"][0]
        self.assertEqual(first["barriers"], 2)
        self.assertEqual(first["barrier_ns"], 1030000000)
        self.assertEqual(first["group_gap_ns"], 78125000)
        self.assertEqual(first["span_ns"], 5 * SECOND)
        phases = first["end_to_end"]
        self.assertEqual(phases["last_barrier_ns"], SECOND)
        self.assertEqual(phases["write_ns"] + phases["intra_group_gap_ns"]
                         + first["group_gap_ns"], first["span_ns"])

    def test_position_changes_and_spurious_barriers_invalidate_the_write_window(self):
        path = self.root / "m0.trace"
        original = path.read_text()
        rewind = "01 00 00 00 00 00"
        locate = "92 01 " + "00 " * 13 + "00"
        for offset, cdb in ((0, SYNC), (0, locate), (-4, rewind), (-2, rewind), (-2, locate),
                            (-2, SYNC), (-2, "11 00 00 00 01 00")):
            with self.subTest(offset=offset, cdb=cdb):
                lines = original.splitlines(keepends=True)
                lines[0] = lines[0].replace("70/70", "72/72")
                index = offset if offset else 1
                when = {0: 0, -4: 7, -2: 8}[offset]
                lines[index:index] = commands((when, when, cdb))
                path.write_text("".join(lines))
                row = self.report()["windows"]["single256"]
                self.assertEqual(row["valid"], 2)
                self.assertIsNot(row["meets_90pct"], True)

    def test_no_cherry_picking_drift_invalid_or_unmatched_pairs(self):
        rounds = self.data["pairs"]
        rounds[0]["before"]["conditions"] = "different-drive"
        rounds[1]["after"] = sample(self.root, "drift", 10)
        row = self.report()["windows"]["single256"]
        self.assertEqual(row["valid"], 1)
        self.assertEqual(row["samples"], 3)
        self.assertEqual(len(row["invalid"]), 2)
        self.assertIn("条件", row["invalid"][0]["reason"])
        self.assertAlmostEqual(row["invalid"][1]["drift"], -0.1)
        self.assertIsNone(row["meets_90pct"])
        self.data["pairs"] = rounds[2:] * 3
        row = self.report()["windows"]["single256"]
        self.assertEqual(row["valid"], 1)
        self.assertIsNone(row["meets_90pct"])

    def test_successful_file_versions_count_once_across_rounds_and_workloads(self):
        self.data = example(self.root)
        pairs = self.data["pairs"]
        original = pairs[0]["managed"]["clients"][0]
        pairs[1]["managed"]["clients"][0] = original
        multi = next(p for p in pairs if p["workload"] == "multi")
        multi["managed"]["clients"][0] = original
        row = self.report()["windows"]
        for workload in ("single256", "multi"):
            self.assertEqual(row[workload]["valid"], 2)
            self.assertIsNot(row[workload]["meets_90pct"], True)
            self.assertIn("重复", row[workload]["invalid"][0]["reason"])
        self.assertEqual(row["single256"]["payload_bytes"], 512 * MIB)

    def test_missing_barrier_incomplete_trace_and_wrong_transfer_never_pass(self):
        for old, new in ((SYNC, "10 01 00 00 00 00"), (WRITE, "0a 01 00 00 08 00"),
                         ("SAM_STAT_GOOD", "SAM_STAT_BUSY"), ("70/70", "70/71"),
                         ("2.000000:", "3.000000:")):
            with self.subTest(new=new):
                path = self.root / "m0.trace"
                original = path.read_text()
                self.assertIn(old, original)
                path.write_text(original.replace(old, new))
                row = self.report()["windows"]["single256"]
                path.write_text(original)
                self.assertEqual(row["valid"], 2)
                self.assertFalse(row["meets_90pct"])

    def test_wrong_version_or_digest_fails_even_with_three_good_rounds(self):
        for key, value in (("version", "stale"), ("sha256", "b" * 64), ("bytes", 1)):
            with self.subTest(key=key):
                extra = sample(self.root, "m3", 9)
                extra["clients"] = [put(256 * MIB)]
                extra["clients"][0]["get"][key] = value
                self.data["pairs"][3:] = [dict(workload="single256", managed=extra,
                                              before=sample(self.root, "b3", 9),
                                              after=sample(self.root, "a3", 9))]
                row = self.report()["windows"]["single256"]
                self.assertEqual(row["valid"], 3)
                self.assertIs(row["meets_90pct"], False)
                self.assertIn("GET", row["invalid"][0]["reason"])

    def test_invalid_control_cannot_hide_a_bad_get_or_command_error(self):
        pair = self.data["pairs"][0]
        pair["after"] = sample(self.root, "drift", 10)
        pair["managed"]["clients"][0]["get"]["version"] = "stale"
        row = self.report()["windows"]["single256"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("GET", row["invalid"][0]["reason"])
        pair["managed"]["clients"][0] = put(256 * MIB)
        pair["before"]["conditions"] = "mismatch"
        pair["before"]["trace"] = "missing"
        managed = self.root / pair["managed"]["trace"]
        managed.write_text(managed.read_text().replace("SAM_STAT_GOOD", "SAM_STAT_BUSY"))
        row = self.report()["windows"]["single256"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("命令失败", row["invalid"][0]["reason"])

    def test_incomplete_client_does_not_hide_other_failures_in_the_same_round(self):
        self.data = example(self.root)
        rounds = [p for p in self.data["pairs"] if p["workload"] == "multi"]
        for pair in rounds:
            del pair["managed"]["clients"][0]["end_ns"]
        rounds[0]["managed"]["clients"][1]["get"]["version"] = "stale"
        rounds[1]["managed"]["clients"][1]["status"] = "failed"
        rounds[2]["managed"]["clients"][1]["status"] = "unknown"
        rounds[2]["managed"]["clients"][2]["get"]["sha256"] = "b" * 64
        rounds[2]["after"]["verified"] = False
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        first, second, third = row["invalid"]
        self.assertIn("GET", first["reason"])
        self.assertIn("failed", second["reason"])
        for detail in ("end_ns", "unknown", "GET", "after"):
            self.assertIn(detail, third["reason"])

        rounds[2]["managed"]["clients"] = None
        self.data["pairs"] = [rounds[2]]
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("after", row["invalid"][0]["reason"])

    def test_missing_fields_cannot_hide_independently_checkable_failures(self):
        first, second, third = [pair["managed"]["clients"][0] for pair in self.data["pairs"]]
        del first["bytes"]
        first["get"]["version"] = "stale"
        del second["parts"]
        second["end_ns"] = 5 * SECOND
        del third["sha256"]
        third["get"]["bytes"] = 1
        row = self.report()["windows"]["single256"]
        self.assertIs(row["meets_90pct"], False)
        errors = row["invalid"]
        self.assertIn("GET", errors[0]["reason"])
        self.assertIn("持久化", errors[1]["reason"])
        self.assertIn("GET", errors[2]["reason"])

    def test_bad_digest_remains_a_failure_alongside_missing_put_or_get_fields(self):
        for source, field in (("PUT", "bytes"), ("GET", "version"),
                              ("PUT", "sha256"), ("PUT", "get")):
            with self.subTest(source=source, field=field):
                client = put(256 * MIB)
                self.data["pairs"][0]["managed"]["clients"] = [client]
                get = client["get"]
                client["sha256"] = get["sha256"] = "x"
                record = client if source == "PUT" else get
                del record[field]
                row = self.report()["windows"]["single256"]
                self.assertIs(row["meets_90pct"], False)
                reason = row["invalid"][0]["reason"]
                self.assertIn("SHA-256", reason)
                self.assertIn(field.lower(), reason.lower())
                for record in (client, get):
                    if "sha256" in record:
                        record["sha256"] = "a" * 64
                row = self.report()["windows"]["single256"]
                self.assertIsNone(row["meets_90pct"])
                self.assertEqual(row["valid"], 2)

    def test_missing_control_does_not_hide_impossible_client_duration(self):
        pair = self.data["pairs"][0]
        del pair["before"]
        pair["managed"]["clients"][0].update(end_ns=1)
        row = self.report()["windows"]["single256"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("持久化", row["invalid"][0]["reason"])

    def test_queue_wait_cannot_cover_durability_but_stays_in_client_time(self):
        client = self.data["pairs"][0]["managed"]["clients"][0]
        client.update(queue_ns=100_000_000, end_ns=7 * SECOND)
        row = self.report()["windows"]["single256"]
        self.assertIs(row["meets_90pct"], False)
        self.assertEqual(row["valid"], 2)
        client["end_ns"] += client["queue_ns"]
        row = self.report()["windows"]["single256"]
        self.assertTrue(row["meets_90pct"])
        self.assertEqual(row["rounds"][0]["client_ns"], 7_100_000_000)

    def test_range_starting_at_or_after_file_success_is_a_failure_even_with_missing_fields(self):
        self.data = example(self.root)
        clients = [p["managed"]["clients"][0] for p in self.data["pairs"] if p["workload"] == "range"]
        for delay, client in enumerate(clients[:2]):
            client["part_windows"][-1].update(start_ns=client["end_ns"] + delay,
                                              end_ns=client["end_ns"] + SECOND)
        del clients[1]["start_ns"], clients[1]["bytes"], clients[1]["part_windows"][-1]["end_ns"]
        row = self.report()["windows"]["range"]
        self.assertIs(row["meets_90pct"], False)
        self.assertEqual(row["valid"], 1)
        for item in row["invalid"]:
            self.assertIn("分段发起", item["reason"])

    def test_range_cannot_use_file_open_time_before_offset_zero(self):
        self.data = example(self.root)
        rounds = [pair for pair in self.data["pairs"] if pair["workload"] == "range"]
        first, second, last = [pair["managed"]["clients"][0] for pair in rounds]
        for part in first["part_windows"]:
            part.update(start_ns=20 * SECOND - 1_000_000, end_ns=20 * SECOND)
        second["part_windows"][0].update(start_ns=8 * SECOND + 1, end_ns=10 * SECOND)
        last["part_windows"][0].update(start_ns=8 * SECOND, end_ns=10 * SECOND)
        last["queue_ns"] = 100_000_000
        row = self.report()["windows"]["range"]
        self.assertIs(row["meets_90pct"], False)
        self.assertEqual(row["valid"], 1)
        self.assertEqual(row["rounds"][0]["client_ns"], 20 * SECOND)

    def test_shared_barrier_must_fit_after_every_member_can_supply_data(self):
        self.data = example(self.root)
        multi = next(p for p in self.data["pairs"] if p["workload"] == "multi")
        clients = multi["managed"]["clients"]
        clients[0]["end_ns"] = 12 * SECOND + 100_000_000
        clients[-1]["start_ns"] = 10 * SECOND
        mixed = next(p for p in self.data["pairs"] if p["workload"] == "mixed")
        mixed["managed"]["clients"][0]["end_ns"] = 12 * SECOND + 100_000_000
        mixed["managed"]["clients"][-1]["part_windows"][-1].update(
            start_ns=10 * SECOND + 100_000_000, end_ns=11 * SECOND)
        windows = self.report()["windows"]
        for name in ("multi", "mixed"):
            self.assertIs(windows[name]["meets_90pct"], False)
            self.assertEqual(windows[name]["valid"], 2)

    def test_a_long_last_put_does_not_cover_early_success_of_other_members(self):
        self.data = example(self.root)
        pair = next(p for p in self.data["pairs"] if p["workload"] == "multi")
        for client in pair["managed"]["clients"][:-1]:
            client.update(end_ns=1)
        row = self.report()["windows"]["multi"]
        self.assertEqual(row["valid"], 2)
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("持久化", row["invalid"][0]["reason"])

    def test_missing_length_does_not_hide_success_before_first_verified_position(self):
        self.data = example(self.root)
        pair = next(p for p in self.data["pairs"] if p["workload"] == "multi")
        clients = pair["managed"]["clients"]
        clients[0]["end_ns"] = 3 * SECOND
        del clients[-1]["bytes"], clients[-1]["get"]["bytes"]
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("首次验位", row["invalid"][0]["reason"])

    def test_all_files_require_a_common_first_write_time_and_contiguous_slots(self):
        self.data = example(self.root)
        rounds = [p for p in self.data["pairs"] if p["workload"] == "multi"]
        # The last 256 MiB starts at 8.750 s. The two verified positions
        # are at 4.990 s and 12 s, relative to the first WRITE.
        shift = 500 * SECOND
        for pair, start, end in zip(rounds, (9 * SECOND, 8_750_000_001, 8_750_000_000),
                                    (10 * SECOND, 12 * SECOND, 12 * SECOND)):
            run = pair["managed"]
            add_group_barrier(self.root, run)
            for client in run["clients"]:
                client.update(start_ns=shift, end_ns=shift + 12 * SECOND, queue_ns=0)
            run["clients"][0].update(start_ns=shift + start, end_ns=shift + end)
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertEqual(row["valid"], 1)
        self.assertEqual(row["rounds"][0]["pair"], self.data["pairs"].index(rounds[-1]) + 1)

    def clients_with_two_barriers(self, workload="multi", writes=128):
        pair = next(p for p in example(self.root)["pairs"] if p["workload"] == workload)
        self.data["pairs"] = [pair]
        run = pair["managed"]
        add_group_barrier(self.root, run, writes)
        for client in run["clients"]:
            client.update(end_ns=12 * SECOND, queue_ns=0)
        return run["clients"]

    def test_ordinary_file_cannot_hide_early_success_with_extra_part_windows(self):
        self.data = example(self.root)
        run = next(p["managed"] for p in self.data["pairs"] if p["workload"] == "multi")
        add_group_barrier(self.root, run)
        clients = run["clients"]
        for client in clients:
            client.update(end_ns=12 * SECOND, queue_ns=0)
        clients[0].update(start_ns=9 * SECOND, end_ns=10 * SECOND)
        extra = dict(offset=256 * MIB, bytes=256 * MIB, start_ns=0, end_ns=1)
        clients[-1]["part_windows"] = [extra]
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("分段覆盖", row["invalid"][0]["reason"])
        clients[0].update(start_ns=0, end_ns=12 * SECOND)
        extra["offset"] = 0
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("普通文件", row["invalid"][0]["reason"])
        clients[-1]["part_windows"] = []
        self.assertTrue(self.report()["windows"]["multi"]["meets_90pct"])

    def test_missing_key_or_size_cannot_hide_impossible_order(self):
        for field, explicit_null in (("key", False), ("bytes", False), ("bytes", True)):
            with self.subTest(field=field, explicit_null=explicit_null):
                clients = self.clients_with_two_barriers()
                if explicit_null:
                    clients[-1][field] = None
                else:
                    del clients[-1][field]
                clients[0].update(start_ns=9 * SECOND, end_ns=10 * SECOND)
                row = self.report()["windows"]["multi"]
                self.assertIs(row["meets_90pct"], False)
                self.assertIn(field, row["invalid"][0]["reason"])
                self.assertIn("同一时间线", row["invalid"][0]["reason"])
                clients[0].update(start_ns=0, end_ns=12 * SECOND)
                row = self.report()["windows"]["multi"]
                self.assertIsNone(row["meets_90pct"])
                self.assertEqual(row["valid"], 0)

    def test_missing_later_size_cannot_hide_excess_early_successes(self):
        clients = self.clients_with_two_barriers()
        del clients[-1]["bytes"], clients[-1]["get"]["bytes"]
        for client in clients[:5]:
            client["end_ns"] = 5 * SECOND
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("累计成功字节", row["invalid"][0]["reason"])
        clients[4]["end_ns"] = 12 * SECOND
        row = self.report()["windows"]["multi"]
        self.assertIsNone(row["meets_90pct"])
        self.assertEqual(row["valid"], 0)

    def test_mixed_timing_uses_the_remaining_file_even_when_its_size_and_parts_are_missing(self):
        for unknown, explicit_null in ((0, False), (4, True)):
            with self.subTest(unknown=unknown, explicit_null=explicit_null):
                clients = self.clients_with_two_barriers("mixed")
                del clients[unknown]["get"]["bytes"]
                clients[unknown].pop("part_windows", None)
                if explicit_null:
                    clients[unknown].update(parts=None, bytes=None)
                else:
                    del clients[unknown]["parts"], clients[unknown]["bytes"]
                clients[1].update(start_ns=9 * SECOND, end_ns=10 * SECOND)
                row = self.report()["windows"]["mixed"]
                self.assertIs(row["meets_90pct"], False)
                self.assertIn("同一时间线", row["invalid"][0]["reason"])
                clients[1].update(start_ns=0, end_ns=12 * SECOND)
                row = self.report()["windows"]["mixed"]
                self.assertIsNone(row["meets_90pct"])
                self.assertEqual(row["valid"], 0)

    def mixed_with_two_missing_lengths(self):
        clients = self.clients_with_two_barriers("mixed", writes=64)
        for client in clients[-2:]:
            del client["parts"], client["bytes"]
        clients[-1]["end_ns"] = 5 * SECOND
        return clients

    def test_short_version_get_cannot_reduce_confirmed_bytes_below_part_coverage(self):
        clients = self.mixed_with_two_missing_lengths()
        clients[-1]["get"]["bytes"] = 256 * MIB
        row = self.report()["windows"]["mixed"]
        self.assertIs(row["meets_90pct"], False)
        reason = row["invalid"][0]["reason"]
        self.assertIn("累计成功字节", reason)
        self.assertIn("分段覆盖", reason)
        # 即使确认在末次验位之后，回读长度仍与分段覆盖矛盾。
        clients[-1]["end_ns"] = 12 * SECOND
        row = self.report()["windows"]["mixed"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("分段覆盖", row["invalid"][0]["reason"])

    def test_only_the_same_file_version_get_can_constrain_missing_mixed_lengths(self):
        clients = self.mixed_with_two_missing_lengths()
        # 首次验位只覆盖 512 MiB。末项回读 1 GiB，不能按普通文件确认。
        del clients[-2]["get"]["bytes"], clients[-1]["part_windows"]
        row = self.report()["windows"]["mixed"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("累计成功字节", row["invalid"][0]["reason"])
        get = clients[-1]["get"]
        for field in ("key", "version", "bytes"):
            with self.subTest(missing=field):
                value = get.pop(field)
                row = self.report()["windows"]["mixed"]
                self.assertIsNone(row["meets_90pct"])
                self.assertEqual(row["valid"], 0)
                get[field] = value

    def test_mixed_part_coverage_rules_out_a_short_file_even_without_part_timestamps(self):
        clients = self.mixed_with_two_missing_lengths()
        large = clients[-1]
        windows = large["part_windows"]
        bare = [dict(offset=p["offset"], bytes=p["bytes"]) for p in windows]
        for evidence, parts in (("both", windows), ("parts", windows), ("bare", bare[:2]),
                                ("tail", bare[-1:]), ("prefix", bare[:1]), ("none", [])):
            with self.subTest(evidence=evidence):
                if evidence != "both":
                    for client in clients[-2:]:
                        client["get"].pop("bytes", None)
                large["part_windows"] = parts
                row = self.report()["windows"]["mixed"]
                if evidence in ("prefix", "none"):
                    self.assertIsNone(row["meets_90pct"])
                else:
                    self.assertIs(row["meets_90pct"], False)
                    self.assertIn("累计成功字节", row["invalid"][0]["reason"])
                self.assertEqual(row["valid"], 0)

    def test_known_bytes_still_bound_early_successes_with_ambiguous_mixed_sizes(self):
        # 前 64 条 WRITE 仅覆盖 512 MiB。两份缺记录的文件无法区分大小。
        clients = self.clients_with_two_barriers("mixed", writes=64)
        for client in clients[-2:]:
            del client["parts"], client["bytes"], client["get"]["bytes"]
            client.pop("part_windows", None)
        for client in clients[:3]:
            client["end_ns"] = 5 * SECOND
        row = self.report()["windows"]["mixed"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("累计成功字节", row["invalid"][0]["reason"])
        clients[2]["end_ns"] = 12 * SECOND
        clients[3]["end_ns"] = 5 * SECOND
        row = self.report()["windows"]["mixed"]
        self.assertIs(row["meets_90pct"], False)
        self.assertIn("累计成功字节", row["invalid"][0]["reason"])
        # 两项成功时，下标 3 的请求可能是普通文件，不能仅因大小缺失就判失败。
        clients[1]["end_ns"] = 12 * SECOND
        row = self.report()["windows"]["mixed"]
        self.assertIsNone(row["meets_90pct"])
        self.assertEqual(row["valid"], 0)

    def test_each_part_must_start_by_the_write_covering_its_first_byte(self):
        self.data = example(self.root)
        # 最迟第 8 秒开始写。纯分段的第二段起点在第 2 个槽位，
        # 混合时允许将四个普通文件都排到前面，最迟占第 6 个槽位。
        for name, limit in (("range", 9_250_000_000), ("mixed", 14_250_000_000)):
            rounds = [p for p in self.data["pairs"] if p["workload"] == name]
            for pair, delay in zip(rounds, (-1, 0, 1)):
                part = pair["managed"]["clients"][-1]["part_windows"][1]
                part.update(start_ns=limit + delay, end_ns=15 * SECOND)
        windows = self.report()["windows"]
        for name in ("range", "mixed"):
            self.assertIs(windows[name]["meets_90pct"], False)
            self.assertEqual(windows[name]["valid"], 2)
            self.assertIn("同一时间线", windows[name]["invalid"][0]["reason"])

    def test_confirmed_bytes_never_exceed_bytes_verified_by_each_barrier(self):
        self.data = example(self.root)
        rounds = [p for p in self.data["pairs"] if p["workload"] == "multi"]
        for pair, early, end in zip(rounds, (7, 5, 4), (3 * SECOND, 5 * SECOND, 4_990_000_000)):
            run = pair["managed"]
            add_group_barrier(self.root, run)
            for client in run["clients"]:
                client["queue_ns"] = 0
            for client in run["clients"][:early]:
                client["end_ns"] = end
        row = self.report()["windows"]["multi"]
        self.assertIs(row["meets_90pct"], False)
        self.assertEqual(row["valid"], 1)
        self.assertEqual(row["rounds"][0]["pair"], self.data["pairs"].index(rounds[-1]) + 1)

    def test_small_hot_p95_counts_unsuccessful_requests_after_every_success(self):
        def bucket(concurrency, mix, failures, delay):
            clients = [put(4096, delay, key=f"{mix}-{i}") for i in range(20 - len(failures))]
            clients.extend(dict(bytes=4096, status=s, start_ns=0, end_ns=SECOND) for s in failures)
            return dict(bytes=4096, concurrency=concurrency, mix=mix, hot=True,
                        expected=20, clients=clients)

        self.data = dict(environment="synthetic", small=[
            bucket(20, "pure", ["timeout"], 5 * SECOND),
            bucket(20, "mixed", ["failed", "unknown"], SECOND),
            bucket(20, "slow", [], 5 * SECOND + 1),
        ])
        pure, mixed, slow = self.report()["small"]
        self.assertEqual(pure["samples"], 20)
        self.assertEqual(pure["p50_ns"], 5 * SECOND)
        self.assertEqual(pure["p95_ns"], 5 * SECOND)
        self.assertIsNone(pure["p99_ns"])
        self.assertEqual(pure["completed_s"], 3.8)
        self.assertTrue(pure["meets_5s"])
        self.assertIsNone(mixed["p95_ns"])
        self.assertFalse(mixed["meets_5s"])
        self.assertEqual(mixed["counts"]["unknown"], 1)
        self.assertFalse(slow["meets_5s"])

    def test_small_files_require_distinct_versions_and_real_concurrency(self):
        self.data = dict(environment="synthetic", small=[example(self.root)["small"][0]])
        bucket = self.data["small"][0]
        clients = bucket["clients"]
        clients[1] = clients[0]
        self.assertEqual(self.run_cli().returncode, 2)
        clients[1] = put(4096, SECOND, key="second")
        bucket["concurrency"] = 1
        self.assertEqual(self.run_cli().returncode, 2)
        for i, client in enumerate(clients):
            client.update(start_ns=i * SECOND, end_ns=(i + 1) * SECOND)
        self.assertTrue(self.report()["small"][0]["meets_5s"])
        self.data["small"].append(dict(bucket, mix="other"))
        self.assertEqual(self.run_cli().returncode, 2)

    def test_rejection_reason_waiting_and_unobserved_metrics(self):
        one = put(65536, SECOND)
        one.update(admitted=True, queue_ns=0, yields=1)
        rejected = dict(status="rejected", reason="queue_timeout", admitted=False, queue_ns=10**8,
                        start_ns=0, end_ns=10**8, bytes=65536, yields=0)
        bucket = dict(bytes=65536, concurrency=2, mix="burst", expected=2, hot=True,
                      clients=[one, rejected], buffer_peak_bytes=65536, inflight_peak_bytes=1234)
        self.data = dict(environment="synthetic", small=[bucket])
        row, = self.report()["small"]
        self.assertEqual(row["admitted"], 1)
        self.assertEqual(row["rejections"], {"queue_timeout": 1})
        self.assertEqual(row["max_queue_ns"], 10**8)
        self.assertEqual(row["yields"], 1)
        self.assertEqual(row["buffer_peak_bytes"], 65536)
        self.assertEqual(row["inflight_peak_bytes"], 1234)
        self.assertIsNone(row["rss_peak_bytes"])
        del one["queue_ns"], one["admitted"], one["yields"]
        row, = self.report()["small"]
        for key in ("admitted", "max_queue_ns", "queue_ns", "yields"):
            self.assertIsNone(row[key])

    def test_application_copies_per_effective_gib_preserve_missing_and_measured_zero(self):
        for i, pair in enumerate(self.data["pairs"]):
            pair["managed"].update(buffer_peak_bytes=(i + 1) * MIB, copies={
                "receive": {"necessary": dict(bytes=128 * MIB, calls=4),
                            "extra": dict(bytes=0, calls=0)},
                "digest": {"extra": dict(bytes=16, calls=1)},
            })
        del self.data["pairs"][0]["managed"]["copies"]["digest"]
        row = self.report()["windows"]["single256"]
        self.assertEqual(row["buffer_peak_bytes"], 3 * MIB)
        copies = row["copies"]
        self.assertEqual(copies["receive"]["necessary"]["bytes_per_GiB"], 512 * MIB)
        self.assertEqual(copies["receive"]["necessary"]["calls_per_GiB"], 16)
        self.assertEqual(copies["receive"]["extra"]["calls_per_GiB"], 0)
        for stage in ("reorder", "digest", "submit"):
            self.assertIsNone(copies[stage]["extra"])

    def test_malformed_incomplete_or_nonfinite_input_is_not_a_report(self):
        pair = self.data["pairs"][0]
        cold = dict(bytes=MIB, concurrency=1, mix="pure", hot=False,
                    expected=1, clients=[put(MIB, SECOND)])
        for fields in (dict(pairs=[pair], drift_ppm=float("nan")),
                       dict(pairs=[pair], drift_ppm=-1),
                       dict(small=[dict(cold, buffer_peak_bytes=float("inf"))]),
                       dict(small=[dict(cold, rss_peak_bytes=True)]),
                       dict(small=[dict(cold, expected=2)]), dict(small=[cold, cold]), {}):
            with self.subTest(fields=list(fields)):
                self.data = dict(environment="synthetic", **fields)
                result = self.run_cli()
                self.assertEqual(result.returncode, 2)
                self.assertNotIn("Traceback", result.stderr)
                self.assertEqual(result.stdout, "")
        self.data = dict(environment="software", small=[cold])
        self.assertIsNone(self.report()["small"][0]["meets_5s"])

    def test_one_nanosecond_below_target_and_cross_round_layout_change(self):
        last = self.root / "m2.trace"
        last.write_text(last.read_text().replace("17.000000:", "17.000000001:"))
        row = self.report()["windows"]["single256"]
        self.assertEqual(row["valid"], 3)
        self.assertFalse(row["meets_90pct"])
        for name in ("before", "managed", "after"):
            run = self.data["pairs"][2][name]
            run["record_bytes"] //= 2
            path = self.root / run["trace"]
            path.write_text(path.read_text().replace(WRITE, "0a 01 00 00 20 00"))
        row = self.report()["windows"]["single256"]
        self.assertEqual(row["valid"], 2)
        self.assertIsNone(row["meets_90pct"])

    def test_concurrency_requires_overlapping_requests_and_observed_parts(self):
        self.data = example(self.root)
        for pair in self.data["pairs"]:
            if pair["workload"] == "multi":
                for i, client in enumerate(pair["managed"]["clients"]):
                    client.update(start_ns=i * 20 * SECOND, end_ns=(i + 1) * 20 * SECOND)
            elif pair["workload"] == "range":
                pair["managed"]["clients"][0].pop("part_windows", None)
            elif pair["workload"] == "mixed":
                for i, part in enumerate(pair["managed"]["clients"][-1]["part_windows"]):
                    part.update(start_ns=i * SECOND, end_ns=(i + 1) * SECOND)
        windows = self.report()["windows"]
        for workload in ("multi", "range", "mixed"):
            self.assertEqual(windows[workload]["valid"], 0, workload)
        # 八次串行成功不能共享一道屏障。两个分段档只缺少并发证据。
        self.assertIs(windows["multi"]["meets_90pct"], False)
        self.assertIsNone(windows["range"]["meets_90pct"])
        self.assertIsNone(windows["mixed"]["meets_90pct"])

    def test_parts_require_complete_ordered_256_mib_intervals_for_range_and_mixed(self):
        self.data = example(self.root)
        pair = next(p for p in self.data["pairs"] if p["workload"] == "range")
        client = pair["managed"]["clients"][0]
        for count in (True, 1.0):
            with self.subTest(count=count):
                client["parts"] = count
                row = report.windows(self.root, [pair], self.data["drift_ppm"], set())["range"]
                self.assertEqual(row["valid"], 0)
                self.assertIsNone(row["meets_90pct"])
        client["parts"] = 8
        for workload in ("range", "mixed"):
            rounds = [p for p in self.data["pairs"] if p["workload"] == workload]
            missing, overlap, short = [p["managed"]["clients"][-1]["part_windows"] for p in rounds]
            del missing[0]["offset"]
            overlap[1]["offset"] = 0
            short[-1]["bytes"] -= 1
        windows = self.report()["windows"]
        for workload in ("range", "mixed"):
            self.assertEqual(windows[workload]["valid"], 0)
            self.assertIsNone(windows[workload]["payload_bytes"])

    def test_example_separates_single_multi_range_mixed_and_small_sizes(self):
        self.data = example(self.root)
        out = self.report()
        self.assertEqual(len(out["windows"]), 5)
        self.assertEqual([s["bytes"] for s in out["small"]], [4096, 65536, 524288, MIB])
        for name in ("single2g", "multi", "range", "mixed"):
            row = out["windows"][name]
            self.assertEqual(row["payload_bytes"], 6442450944)
            self.assertTrue(row["meets_90pct"])
        multi = next(p for p in self.data["pairs"] if p["workload"] == "multi")
        clients = multi["managed"]["clients"]
        clients[-1] = clients[0]
        self.assertFalse(self.report()["windows"]["multi"]["meets_90pct"])


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--example":
        directory = Path(sys.argv[2])
        directory.mkdir()
        (directory / "input.json").write_text(json.dumps(example(directory), indent=2))
    else:
        unittest.main()
