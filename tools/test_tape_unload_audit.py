"""卸载跟踪使用命令发起线程定位同一条通道。"""
import json
import tempfile
import unittest
from dataclasses import replace
from pathlib import Path

import tape_unload_audit as audit


def trace(events):
    # Deliberately give unrelated issuers the same comm, and complete in IRQ context.
    yield f"# entries-in-buffer/entries-written: {len(events)}/{len(events)} #P:2"
    for timestamp, phase, tid, raw in events:
        result = "" if phase == "start" else (
            " result=(driver=DRIVER_OK host=DID_OK message=COMMAND_COMPLETE status=SAM_STAT_GOOD)")
        task = f"ltfsd-drive-117-{tid}" if phase == "start" else "irq-pci-710"
        yield (f" {task} [000] ....... {timestamp:.6f}: scsi_dispatch_cmd_{phase}: "
               f"host_no=5 channel=0 id=0 lun=0 cmnd=(example raw={raw}){result}")


class CaptureTests(unittest.TestCase):
    def test_foreign_motion_inside_long_locate(self):
        raw = "92 02 00 00 00 00 00 00 00 00 00 02 00 00 00 00"
        rewind = "01 00 00 00 00 00"
        inquiry = "12 00 00 00 60 00"
        lines = trace([(1, "start", 20, raw),
                       (2, "start", 21, inquiry), (3, "done", 0, inquiry),
                       (4, "start", 22, rewind), (5, "done", 0, rewind),
                       (6, "done", 0, raw)])
        commands = audit.parse_trace(lines, "5:0:0:0")
        self.assertEqual([(c.tid, c.raw[0]) for c in commands], [(20, 146), (21, 18), (22, 1)])
        self.assertEqual([c.tid for c in commands if c.tid != 20 and not c.is_inquiry()], [22])


class IntervalTests(unittest.TestCase):
    def test_command_overlaps_left_edge_even_if_it_started_before_window(self):
        clock = audit.Clock(0, 0, 100_000_000, 100_000_000)
        peer = [audit.Command(a, b, 20, bytes.fromhex(raw), "SAM_STAT_GOOD")
                for a, b, raw in [(1, 30_000_000, "010000000000"),
                                  (40_000_000, 50_000_000, "12018000fc00"),
                                  (90_000_000, 95_000_000, "120000006000")]]
        report = audit.inspect_peer(peer, clock, 20_000_000, 60_000_000, {20})
        self.assertEqual(report["probes"], 1)
        self.assertEqual(report["unexpected"], 1)
        self.assertEqual(report["first_unexpected"]["cdb"], "010000000000")


def timeline(codes, origin=0, step=100):
    result = []
    for i, code in enumerate(codes):
        mark = code == "080008000000" and (codes[i-1] != code or codes[i+1] != code)
        result.append(audit.Command(origin + i*step, origin + i*step + 9*step//10, 10,
                                    bytes.fromhex(code), "SAM_STAT_CHECK_CONDITION" if mark else "SAM_STAT_GOOD"))
    return result


class UnloadTests(unittest.TestCase):
    def sample(self, block=23):
        dp = audit.locate(1, block).hex()
        ip = "92020000000000000000000400000000"
        label = "92020000000000000000000200000000"
        dp_read = [dp] + ["080008000000"] * 3 + ["921a0001000000000000000000000000"]
        ip_read = [ip] + ["080008000000"] * 3 + ["921a0000000000000000000000000000"]
        vci0 = "8c00000000000000080c000002000000"
        vci1 = "8c00000000000001080c000002000000"
        vcr = "8c000000000000000009000002000000"
        commands = (["1b0000000100", label, "080001000000"] + dp_read +
                    ["100000000000"] + dp_read + [label, "080001000000"] + ip_read +
                    [ip, "100100000100", "0a0000008100", "100000000100", "100000000000"] +
                    ip_read + [vcr, vci0, "8d0100000000000000000000004f0000", vci0,
                               vci1, "8d0100000000000100000000004f0000", vci1] +
                    ip_read + [vcr, "5e030000000000040000", "34000000000000000000",
                               vcr, "1b0000000000"])
        return timeline(commands)

    def test_compact_single_record_dp_must_agree_across_the_barrier(self):
        commands = self.sample()
        _, second = self.dp_seeks(commands)
        commands[second+2] = replace(commands[second+2], status=audit.CHECK)
        with self.assertRaises(ValueError):
            audit.layout(commands, 23)

    def test_repeated_or_interrupted_home_cannot_reset_timer(self):
        codes = [c.raw.hex() for c in self.sample()]
        for prefix in (codes[3:8], codes[3:9] + ["010000000000"], codes[3:7] + ["010000000000"]):
            with self.subTest(prefix=prefix), self.assertRaises(ValueError):
                audit.layout(timeline(codes[:3] + prefix + codes[3:]), 23)

    def test_prior_dp_check_and_fixed_get_are_outside_the_home_window(self):
        codes = [c.raw.hex() for c in self.sample()]
        prior = codes[3:7] + [audit.locate(1, 17).hex(), "080100000400"]
        facts = audit.layout(timeline(codes[:3] + prior + codes[3:]), 23)
        self.assertEqual(facts["start_ns"], (3 + len(prior))*100)

    guard = [audit.VCR, *audit.VCI, audit.FULL_STATUS, audit.POSITION, audit.FULL_STATUS]

    def after_get(self, block=19, *, direct=False, checks=None, seek=False, repeat=False):
        codes = [c.raw for c in self.sample()]
        target = audit.locate(1, 23)
        start = codes.index(target)
        load, home = codes[:start], codes[start:]
        before_sync = home.index(audit.SYNC)
        first, rest = home[1:before_sync], home[before_sync:]
        get = [audit.locate(1, block), bytes.fromhex("080100000400")]
        if not direct:
            get = [target, *first[:-1], *get]
        guard = self.guard if checks is None else checks
        fallback = [target, audit.POSITION] if seek else []
        tail = home if repeat else rest[1:]
        sample = load + get + guard + fallback + first + [audit.POSITION, audit.SYNC] + tail
        return timeline([c.hex() for c in sample])

    def no_get(self):
        # Before going home the periodic worker reads its own Full, then releases the lane.
        opening = audit.locate(1, 23)
        full = [opening, audit.POSITION] + [audit.INDEX_READ, audit.POSITION] * 3
        finish = [bytes.fromhex(s) for s in (
            "100100000100", "0a0000012000", "100000000100", "34000000000000000000",
            "100000000000", "8c000000000000000009000002000000",
            "8d0100000000000000000000004f0000", "8d0100000000000100000000004f0000")]
        verify = [*audit.VCI, audit.VCR, audit.POSITION, audit.FULL_STATUS]
        poll_and_check = [bytes.fromhex(s) for s in (
            "000000000000", "4d006e00000000200000", "5a001100000000020000",
            "8c000000000000010001000002000000", "8c000000000000010000000002000000",
            "8c000000000000000001000002000000", "8c000000000000000000000002000000",
            "000000000000", "5a001001000000008000", "8c000000000000000009000002000000")]
        sample = [c.raw for c in self.sample()]
        tail = sample[sample.index(audit.SYNC):]
        raw = ([audit.LOAD, audit.locate(1), audit.POSITION, audit.POSITION] + finish + verify
               + full + poll_and_check + self.guard + full + [audit.locate(1), audit.POSITION] + tail)
        commands = timeline([x.hex() for x in raw])
        # 屏障后的紧凑序列仍实读同一条 DP 短记录。
        data = len(raw) - len(tail) + 3
        commands[data] = replace(commands[data], status=audit.CHECK)
        return commands

    @staticmethod
    def dp_seeks(cmds):
        return [i for i, c in enumerate(cmds) if c.raw == audit.locate(1, 23)][:2]

    def test_periodic_readback_without_get_precedes_the_home_timer(self):
        cmds = self.no_get()
        first, home = self.dp_seeks(cmds)
        poll = next(i for i, c in enumerate(cmds) if c.raw == audit.TEST_READY)
        precheck = next(c for c in reversed(cmds[:home]) if c.raw == audit.POSITION)
        eod = next(i for i, c in enumerate(cmds[home:], home) if c.raw == audit.locate(1))
        facts = audit.layout(cmds, 23)
        self.assertFalse(facts["dp_opened_in_place"])
        self.assertEqual(facts["start_ns"], precheck.start)
        self.assertEqual(facts["first_dp_ms"], (cmds[eod+1].end - precheck.start)/1e6)
        self.assertEqual(facts["periodic_readback_ms"], (cmds[poll-1].end - cmds[first].start)/1e6)

    def test_two_record_periodic_readback_does_not_move_the_home_boundary(self):
        load = [c.raw for c in self.no_get()]
        home = self.dp_seeks(self.no_get())[1]
        full_write = bytes.fromhex("0a0008000000")
        partial_write = bytes.fromhex("0a0000012000")
        load.insert(load.index(partial_write), full_write)
        dp = [audit.locate(1, 23), audit.POSITION, *([audit.INDEX_READ, audit.POSITION]*4)]
        ip = [audit.locate(0, 4), audit.POSITION, *([audit.INDEX_READ, audit.POSITION]*3),
              audit.locate(0), audit.POSITION]
        old = load.index(audit.locate(1, 23))
        opening = load[:old] + dp + load[old+8:home+1]
        vci = [audit.VCI[0], audit.WRITE_VCI[0], audit.VCI[0], audit.VCI[1], audit.WRITE_VCI[1], audit.VCI[1]]
        raw = [*opening, *dp, audit.locate(1), audit.POSITION, audit.POSITION, audit.SYNC, audit.POSITION,
               *dp, audit.locate(1), audit.POSITION, audit.locate(0, 2), bytes.fromhex("080001000000"),
               *ip, audit.locate(0, 4), audit.MODE_DEVICE, audit.POSITION, audit.LEADING_MARK,
               partial_write, audit.TRAILING_MARK, audit.POSITION, audit.SYNC, audit.POSITION,
               *ip, audit.VCR, *vci, *ip, *dp, audit.locate(1), audit.POSITION, audit.VCR,
               audit.FULL_STATUS, audit.POSITION, audit.VCR, audit.UNLOAD]
        cmds = timeline([c.hex() for c in raw])
        for i, c in enumerate(raw):
            if c == audit.locate(1, 23):
                cmds[i+4] = replace(cmds[i+4], status=audit.GOOD)
        facts = audit.layout(cmds, 23)
        self.assertEqual(facts["start_ns"], cmds[len(opening)-2].start)
        self.assertEqual(facts["periodic_readback_ms"], .00099)
        for i in (raw.index(full_write), old+4, old+5, len(opening)+5):
            with self.subTest(missing=i), self.assertRaises(ValueError):
                audit.layout(cmds[:i] + cmds[i+1:], 23)

        # 同一 DP 的 SG 路线也可能在首次定位前读卷标，且归槽前没有周期提交。
        prefix = [audit.LOAD, audit.TEST_READY, audit.MODE_DEVICE, audit.VCR, audit.VCR,
                  *audit.VCI, audit.locate(1, 2), bytes.fromhex("080001000000")]
        lane = timeline([c.hex() for c in prefix]) + cmds[len(opening):-2]
        lane += timeline([audit.SPACE_EOD.hex(), audit.POSITION.hex(), audit.VCR.hex(),
                          audit.UNLOAD.hex()], origin=cmds[-2].start)
        label_first = audit.layout(lane, 23)
        self.assertEqual(label_first["prior_label_locates"]["dp"], 1)
        self.assertIsNone(label_first["periodic_readback_ms"])
        self.assertTrue(label_first["final_dp_eod_recheck"])

    def test_no_get_when_no_idle_poll_is_due(self):
        cmds = self.no_get()
        poll, check = [i for i, c in enumerate(cmds) if c.raw == audit.TEST_READY]
        facts = audit.layout(cmds[:poll] + cmds[check:], 23)
        with_poll = audit.layout(cmds, 23)
        self.assertEqual(facts["periodic_readback_ms"], with_poll["periodic_readback_ms"])
        self.assertEqual(facts["start_ns"], with_poll["start_ns"])

    def test_periodic_readback_cannot_hide_partial_or_repeated_home(self):
        cmds = self.no_get()
        first, home = self.dp_seeks(cmds)
        raw = [c.raw.hex() for c in cmds]
        with self.assertRaises(ValueError):
            audit.layout(cmds[:1] + [replace(cmds[1], raw=audit.locate(0))] + cmds[2:], 23)
        for i in range(1, home + 2):
            if cmds[i].raw == audit.FULL_STATUS:
                continue
            with self.subTest(removed=i), self.assertRaises(ValueError):
                audit.layout(cmds[:i] + cmds[i+1:], 23)
        for extra in (raw[first:home], [audit.POSITION.hex()], ["010000000000"], ["080100000400"]):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                audit.layout(timeline(raw[:home] + extra + raw[home:]), 23)
        for index in (first+2, first+6):
            with self.subTest(mark=index), self.assertRaises(ValueError):
                audit.layout(cmds[:index] + [replace(cmds[index], status=audit.GOOD)] + cmds[index+1:], 23)

    def test_first_dp_window_includes_precheck_and_fallback(self):
        for direct in (False, True):
            for seek in (False, True):
                commands = self.after_get(18 if seek else 19, direct=direct, seek=seek)
                facts = audit.layout(commands, 23)
                positions = [c for c in commands if c.raw == audit.POSITION]
                self.assertEqual(facts["dp_opened_in_place"], not seek)
                self.assertEqual(facts["start_ns"], positions[0].start)
                self.assertEqual(facts["first_dp_ms"], (positions[-2].end - positions[0].start)/1e6)

    def test_reject_ambiguous_home_checks_and_missing_position(self):
        guard = self.guard
        for seek in (True, False):
            for invalid in (guard + guard, guard + [audit.POSITION], guard + [bytes(6)],
                            guard + [audit.SYNC], [audit.POSITION, *guard[:-2]]):
                with self.subTest(seek=seek, checks=invalid), self.assertRaises(ValueError):
                    audit.layout(self.after_get(checks=invalid, seek=seek), 23)
            cmds = self.after_get(seek=seek)
            for i, cmd in enumerate(cmds):
                if cmd.raw != audit.POSITION:
                    continue
                with self.assertRaises(ValueError):
                    audit.layout(cmds[:i] + [replace(cmd, status="SAM_STAT_BUSY")] + cmds[i+1:], 23)
                if i and cmds[i-1].raw[0] == 0x92:
                    with self.assertRaises(ValueError):
                        audit.layout(cmds[:i] + cmds[i+1:], 23)

    def test_home_without_get_cannot_hide_an_interrupted_precheck(self):
        codes = [c.raw for c in self.sample()]
        start = codes.index(audit.locate(1, 23))
        extra = self.guard + [bytes.fromhex("4d006e00000000200000")] + self.guard
        codes[start:start] = extra
        codes.insert(start+len(extra)+1, audit.POSITION)
        codes.insert(codes.index(audit.SYNC), audit.POSITION)
        with self.assertRaises(ValueError):
            audit.layout(timeline([c.hex() for c in codes]), 23)

    def test_in_place_get_must_end_on_mark(self):
        for invalid in (self.after_get(18), self.after_get(20), self.after_get(18, repeat=True),
                        self.after_get(checks=self.guard[:-2])):
            with self.assertRaises(ValueError):
                audit.layout(invalid, 23)

    def test_direct_get_and_get_after_full_obey_the_same_limits(self):
        for direct in (True, False):
            for seek in (True, False):
                cmd = self.after_get(direct=direct, seek=seek)
                read = next(i for i, c in enumerate(cmd) if c.raw[:2] == bytes([8, 1]))
                for bad in ([], [replace(cmd[read], status=audit.CHECK)],
                            [replace(cmd[read], raw=bytes.fromhex("080100000300"))]):
                    with self.assertRaises(ValueError):
                        audit.layout(cmd[:read] + bad + cmd[read+1:], 23)
                with self.assertRaises(ValueError):
                    audit.layout(self.after_get(20, direct=direct, seek=seek), 23)
                for gap in ([bytes.fromhex("4d006e00000000200000")], [audit.SYNC],
                            [audit.INDEX_READ, audit.locate(1, 19), cmd[read].raw]):
                    with self.assertRaises(ValueError):
                        audit.layout(self.after_get(direct=direct, seek=seek,
                                                    checks=self.guard + gap + self.guard), 23)
                for checks in ([audit.POSITION]*2, self.guard + [audit.SYNC]):
                    with self.assertRaises(ValueError):
                        audit.layout(self.after_get(direct=direct, seek=seek, checks=checks), 23)

    def test_a_malformed_get_cannot_hide_an_earlier_full(self):
        codes = [c.raw.hex() for c in self.sample()]
        data = audit.locate(1, 17).hex()
        for suffix in ([data, "080100000000"], [data, "080100000401"], [data, "080100000800"],
                       [data, "080100000100"], [data, "080100000400", "080100000400"],
                       [data[:-2] + "01", "080100000400"], [data, "080100000400", "080100000300"]):
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                audit.layout(timeline(codes[:7] + suffix + codes[3:]), 23)
        for mark in (4, 6):
            cmds = timeline(codes[:7] + [data, "080100000400"] + codes[3:])
            cmds[mark] = replace(cmds[mark], status="SAM_STAT_GOOD")
            with self.subTest(mark=mark), self.assertRaises(ValueError):
                audit.layout(cmds, 23)

    def test_busy_load_failed_prefix_and_good_filemark_are_inconclusive(self):
        for i, status in [(0, "SAM_STAT_BUSY"), (1, "SAM_STAT_CHECK_CONDITION"), (4, "SAM_STAT_GOOD")]:
            cmds = self.sample()
            cmds[i] = replace(cmds[i], status=status)
            with self.subTest(i=i), self.assertRaises(ValueError):
                audit.layout(cmds, 23)
        cmds = self.sample()
        cmds[0] = replace(cmds[0], status="SAM_STAT_CHECK_CONDITION")
        self.assertEqual(audit.layout(cmds, 23)["load_status"], "SAM_STAT_CHECK_CONDITION")

    def test_block_must_leave_room_for_eod(self):
        for block in (3, 2**32-3, 2**32):
            with self.subTest(block=block), self.assertRaises(ValueError):
                audit.layout(self.sample(block), block)
        audit.layout(self.sample(2**32-4), 2**32-4)

    def test_each_vci_readback_and_vcr_sample_is_required(self):
        cmds = self.sample()
        for i, command in enumerate(cmds):
            if command.raw[0] == 0x8c:
                with self.subTest(i=i), self.assertRaises(ValueError):
                    audit.layout(cmds[:i] + cmds[i+1:], 23)

    def test_ip_label_is_not_dp_evidence(self):
        metrics = audit.layout(self.sample(), 23)
        self.assertEqual(metrics["prior_label_locates"], {"dp": 0, "ip": 1})
        self.assertEqual(metrics["home_partitions"], [1, 0])
        self.assertFalse(metrics["dp_label_located"])
        self.assertFalse(metrics["returned_to_dp"])

    def test_final_dp_eod_recheck_keeps_reservation_and_both_positions(self):
        codes = [c.raw for c in self.sample()]
        dp = codes[3:8] + [audit.POSITION]
        pr, pos, vcr = audit.FULL_STATUS, audit.POSITION, audit.VCR
        space = bytes.fromhex("110300000000")

        def run(checks, readback=dp):
            raw = codes[:-5] + readback + [vcr] + checks + [pr, audit.UNLOAD]
            return audit.layout(timeline([c.hex() for c in raw]), 23)

        legacy = [pr, pos, pr, vcr]
        current = [pr, pos, pr, space, pr, pos, pr, vcr]
        self.assertTrue(run(current)["final_dp_eod_recheck"])
        self.assertFalse(run(legacy)["final_dp_eod_recheck"])
        with self.assertRaises(ValueError):
            run(current, readback=[])
        with self.assertRaises(ValueError):
            run(current, readback=dp[:-1])
        for wrong in ([pos, space, pos, vcr], [pr, space, pos, vcr], [pr, pos, space, vcr],
                      [pr, pos, pos, vcr], [pr, pos, vcr, space, pos], [pr, pos, space, space, pos, vcr],
                      legacy + [pos], [pr, pos, audit.TEST_READY, space, pos, vcr]):
            with self.subTest(wrong=wrong), self.assertRaises(ValueError):
                run(wrong)

    def test_two_physical_paths_must_not_share_one_trace(self):
        with self.assertRaises(ValueError):
            audit.report([("abc", self.sample(), audit.Clock(0, 0, 10_000, 10_000), {21})] * 3, "abc", 10, 23)

    def test_a_missing_sync_or_a_foreign_action_is_not_a_shortcut(self):
        for missing in ("100000000000", "8d0100000000000100000000004f0000", "34000000000000000000"):
            with self.subTest(missing=missing), self.assertRaises(ValueError):
                audit.layout([c for c in self.sample() if c.raw.hex() != missing], 23)

    def test_split_and_malformed_trace_are_inconclusive(self):
        for lines in (["# entries-in-buffer/entries-written: 0/14"],
                      trace([(1, "start", 1, "010000000000")]),
                      trace([(1, "start", 1, "010000000000"), (2, "start", 2, "010000000000")]),
                      ["LOST 5 EVENTS"]):
            with self.assertRaises(ValueError):
                audit.parse_trace(lines, "5:0:0:0")

    def test_identical_vpd_from_another_process_is_not_a_daemon_probe(self):
        identical = [audit.Command(5, 6, tid, bytes.fromhex("12018000fc00"), "SAM_STAT_GOOD")
                     for tid in (40, 41)]
        result = audit.summarize(identical, {40})
        self.assertEqual(result["probes"], 1)
        self.assertEqual(result["unexpected"], 1)
        self.assertEqual(result["first_unexpected"]["tid"], 41)


class CounterTests(unittest.TestCase):
    def test_missing_dispatch_or_in_flight_cut_cannot_look_idle(self):
        cmd = audit.Command(30_000, 40_000, 41, bytes.fromhex("12018000fc00"), "SAM_STAT_GOOD")
        start = [10_000, 301, 301, 0, 1]
        with self.assertRaises(ValueError):
            audit.counter_window([cmd], start, [60_000, 303, 303, 0, 1], {40})
        with self.assertRaises(ValueError):
            audit.counter_window([cmd], [35_000, 301, 301, 0, 1], [60_000, 301, 301, 0, 1], {40})
        with self.assertRaises(ValueError):
            audit.counter_window([cmd], start, [60_000, 302, 302, 0, 2], {40})
        end = [60_000, 302, 302, 0, 1]
        left = replace(cmd, start=1, end=2)
        right = replace(cmd, start=70_000, end=70_001)
        for short in ([cmd], [left, cmd], [cmd, right]):
            with self.assertRaises(ValueError):
                audit.counter_window(short, start, end, {40})
        self.assertEqual(audit.counter_window([left, cmd, right], start, end, {40})["unexpected"], 1)


class ExclusiveTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "sample.json"
        inquiry = "12 01 80 00 fc 00"
        events = []
        for at, tid in [(1, 8), (4, 21), (6, 8), (9, 8)]:
            events.extend([(at, "start", tid, inquiry), (at + .01, "done", 0, inquiry)])
        self.data = dict(
            serial="ABC", hctl="5:0:0:0", trace="\n".join(trace(events)), pid=7, probe_ids=[8],
            first=[2_000_000_000, 12, 12, 0, 0], last=[8_000_000_000, 14, 14, 0, 0],
            exclusive=dict(sg="sg2", start_ns=3_000_000_000, stop_ns=5_000_000_000, second_errno=16),
            samples=[["/dev/bsg/5:0:0:0", 21, 0, "", "01800003414243"]])

    def replay(self):
        self.path.write_text(json.dumps(self.data))
        return audit.sample(self.path)

    def test_alternative_inquiry_is_still_an_unexpected_command(self):
        outcome = self.replay()
        self.assertEqual((outcome["unexpected"], outcome["probes"]), (1, 1))
        self.assertFalse(outcome["authorization"])
        self.assertEqual(outcome["sg_exclusive"], {
            "sg": "sg2", "second_open_busy": True, "bsg_inquiry_tid": 21,
            "held_ms": 2000, "inquiry_ms": 10})
        del self.data["exclusive"]
        self.assertNotIn("sg_exclusive", self.replay())

    def test_ambiguous_open_and_truncated_intervals_fail_closed(self):
        held = self.data["exclusive"]
        for override in ({"sg": "/dev/sg2"}, {"second_errno": 0}, {"start_ns": 2_000_000_000},
                         {"stop_ns": 8_000_000_000}, {"start_ns": 3_999_999_999},
                         {"stop_ns": 4_010_000_001}, {"stop_ns": None}):
            with self.subTest(override=override), self.assertRaises(ValueError):
                self.data["exclusive"] = {**held, **override}
                self.replay()

    def test_bsg_issue_and_serial_must_match(self):
        original = self.data["samples"][0]
        for index, value in [(0, "/dev/bsg/5:0:1:0"), (1, 7), (1, 8), (1, 31), (2, 1),
                             (2, False), (4, "018000034142"), (4, "01800003414244"),
                             (4, "00800003414243"), (4, "01830003414243"), (4, "")]:
            with self.subTest(index=index, value=value), self.assertRaises(ValueError):
                self.data["samples"] = [original.copy()]
                self.data["samples"][0][index] = value
                self.replay()
        for samples in [[], [original, original], [original[:-1]]]:
            with self.subTest(samples=samples), self.assertRaises(ValueError):
                self.data["samples"] = samples
                self.replay()

    def test_sample_diagnostic_and_serial_must_agree_with_response(self):
        inquiry = self.data["samples"][0]
        inquiry[3] = "SCSI Status: Good \n\nWriting 7 bytes of data to stdout\n"
        self.assertEqual(self.replay()["sg_exclusive"]["bsg_inquiry_tid"], 21)
        for bad in (None, {}, "SCSI Status: Check Condition", inquiry[3].replace("7 bytes", "6 bytes")):
            with self.subTest(diagnostic=bad), self.assertRaisesRegex(ValueError, "诊断"):
                inquiry[3] = bad
                self.replay()
        inquiry[3] = ""
        for serial, page in (("测试", "01800003414243"), ("ABC", "0180000341424")):
            with self.subTest(serial=serial), self.assertRaisesRegex(ValueError, "序列号|身份"):
                self.data["serial"] = serial
                inquiry[4] = page
                self.replay()

    def test_wrong_opcode_failure_and_reused_tid_reject_attribution(self):
        text = self.data["trace"]
        for altered in (text.replace("12 01 80 00 fc 00", "12 00 00 00 60 00"),
                        text.replace("SAM_STAT_GOOD", "SAM_STAT_CHECK_CONDITION"),
                        text.replace("-8 [", "-21 [")):
            with self.subTest(), self.assertRaises(ValueError):
                self.data["trace"] = altered
                self.replay()


class RealShapeTests(unittest.TestCase):
    def test_cold_return_and_foreign_action_while_unloading(self):
        codes = [c.raw.hex() for c in UnloadTests().sample()]
        label = codes.index("92020000000000000000000200000000", 3)
        codes[label:label] = ["92020001000000000000000200000000", "080001000000"]
        codes[-5:-5] = codes[3:8]
        issued = timeline(codes, origin=100_000_000, step=100_000)
        clock = audit.Clock(1, 1, 500_000_000, 500_000_000)
        q = bytes.fromhex("12018000fc00")
        peer = [audit.Command(100, 200, 55, q, "SAM_STAT_GOOD"),
                audit.Command(200_000_000, 200_000_020, 55, q, "SAM_STAT_GOOD")]
        move = audit.Command(issued[-1].start + 10, issued[-1].end - 50,
                             10, bytes.fromhex("010000000000"), "SAM_STAT_GOOD")
        report = audit.report([("a", issued, clock, {55}), ("b", peer, clock, {55}),
                               ("c", [peer[0], move, peer[-1]], clock, {55})], "a", 10, 23)
        self.assertEqual(report["dp_full_through_unload"]["unexpected"], 1)
        self.assertEqual(report["layout"]["home_partitions"], [1, 0, 1])
        self.assertEqual(report["layout"]["dp_label_locate_ms"], 0.09)
        self.assertFalse(report["authorization"])
