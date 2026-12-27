"""模拟一个隔离驱动器的 trace 数据，不访问设备。"""
import unittest

import tape_body_rate as rate


def commands(*events):
    for start, end, raw in events:
        for phase, ts in (("start", start), ("done", end)):
            result = (" result=(driver=DRIVER_OK host=DID_OK message=COMMAND_COMPLETE "
                      "status=SAM_STAT_GOOD)") if phase == "done" else ""
            yield (f"  test-1 [000] .... {ts:.6f}: scsi_dispatch_cmd_{phase}: "
                   f"host_no=1 channel=0 id=2 lun=0 data_sgl=0 cmnd=(test raw={raw}){result}\n")


class BodyRate(unittest.TestCase):
    def test_position_through_drain_includes_inter_file_idle(self):
        data = commands((0, 10, "34 00 00 00 00 00 00 00 00 00"),
                        (11, 12, "0a 00 07 a1 20 00"),
                        (13, 15, "34 00 00 00 00 00 00 00 00 00"),
                        (16, 17, "0a 00 07 a1 20 00"),
                        (18, 20, "10 00 00 00 00 00"))
        out = rate.measure(data, "1:0:2:0", "write", 500000, 1000000, 2)
        self.assertEqual(out["elapsed_s"], 10)
        self.assertEqual(out["native_percent"], 5)
        self.assertEqual(out["body_MB_s"], 0.1)
        self.assertEqual(out["barrier_s"], 2)
        self.assertEqual(out["drain_s"], 3)
        self.assertEqual(out["native_budget_s"], 0.5)
        self.assertEqual(out["mean_budget_ms_per_command"], 250)
        self.assertEqual(out["excess_s"], 9.5)

    def test_fixed_write_charges_mode_setup_and_position_recheck(self):
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (2, 3, "55 10 00 00 00 00 00 00 10 00"),
                        (4, 5, "34 00 00 00 00 00 00 00 00 00"),
                        (6, 8, "0a 01 00 00 10 00"),
                        (9, 10, "55 10 00 00 00 00 00 00 10 00"),
                        (11, 13, "10 00 00 00 00 00"))
        out = rate.measure(data, "1:0:2:0", "write", 524288, 8388608, 360)
        self.assertEqual(out["initial_wait_s"], 5)
        self.assertEqual(out["elapsed_s"], 12)
        self.assertEqual(out["drain_s"], 5)

    def test_sequential_boundaries_include_request_gaps_and_reject_straddling(self):
        data = list(commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                             (2, 3, "08 01 00 00 02 00"),
                             (5, 8, "08 01 00 00 02 00"),
                             (9, 10, "08 01 00 00 02 00")))
        args = data, "1:0:2:0", "read", 512, 3072, 4
        files = rate.measure(*args, file_bytes=[1024, 2048])["files"]
        self.assertEqual([f["span_s"] for f in files], [1, 5])
        self.assertEqual(files[1]["preceding_gap_s"], 2)
        self.assertEqual(files[1]["max_command_offset"], 0)
        self.assertEqual(files[1]["first_command"], 2)
        self.assertEqual(files[1]["max_command_s"], 3)
        for lengths in ([2048], [512, 2560], [0, 3072]):
            with self.assertRaises(ValueError):
                rate.measure(*args, file_bytes=lengths)

    def test_boundary_breakdown_excludes_setup_intra_file_and_cleanup(self):
        pos = "34 00 00 00 00 00 00 00 00 00"
        read = "08 01 00 00 01 00"
        pr = "5e 00 00 00 00 00 00 04 00 00"
        data = commands((0, 1, pos), (1, 2, read), (2, 3, pr), (4, 5, read),
                        (6, 7, pr), (7, 9, pos), (10, 12, pr), (13, 14, read),
                        (15, 16, read), (17, 18, pr))
        out = rate.measure(data, "1:0:2:0", "read", 512, 2048, 4, [1024, 512, 512])
        first, second, third = out["files"]
        self.assertIsNone(first["preceding_gap_unattributed_s"])
        self.assertEqual(second["preceding_gap_s"], 8)
        self.assertEqual(second["preceding_gap_commands"], {
            "5e": {"calls": 2, "seconds": 3}, "34": {"calls": 1, "seconds": 2}})
        self.assertEqual(second["preceding_gap_unattributed_s"], 3)
        self.assertEqual(third["preceding_gap_commands"], {})
        self.assertEqual(third["preceding_gap_unattributed_s"], 1)

    def test_index_and_barrier_are_part_of_the_write_boundary(self):
        write = "0a 01 00 00 01 00"
        barrier = "10 00 00 00 00 00"
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (1, 2, write), (2, 3, "0a 00 00 00 40 00"),
                        (3, 5, barrier), (5, 6, write), (6, 8, barrier))
        out = rate.measure(data, "1:0:2:0", "write", 512, 1024, 4, [512, 512])
        second = out["files"][1]
        self.assertEqual(second["preceding_gap_commands"], {
            "0a": {"calls": 1, "seconds": 1}, "10": {"calls": 1, "seconds": 2}})
        self.assertEqual(second["preceding_gap_unattributed_s"], 0)
        self.assertEqual(out["barrier_s"], 4)

    def test_new_locate_supersedes_previous_write_mode_setup(self):
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (2, 3, "55 10 00 00 00 00 00 00 10 00"),
                        (4, 5, "92 02 00 01 00 00 00 00 00 00 00 02 00 00 00 00"),
                        (6, 8, "0a 01 00 00 10 00"),
                        (11, 13, "10 00 00 00 00 00"))
        out = rate.measure(data, "1:0:2:0", "write", 524288, 8388608, 360)
        self.assertEqual(out["initial_wait_s"], 1)
        self.assertEqual(out["elapsed_s"], 8)

    def test_fixed_read_includes_gaps_and_counts_records_once(self):
        data = commands((1, 11, "92 02 00 01 00 00 00 00 00 00 00 02 00 00 00 00"),
                        (12, 13, "08 01 00 00 10 00"),
                        (13, 17, "92 02 00 01 00 00 00 00 00 00 00 12 00 00 00 00"),
                        (18, 19, "08 01 00 00 10 00"))
        out = rate.measure(data, "1:0:2:0", "read", 500000, 16000000, 4)
        self.assertEqual(out["elapsed_s"], 8)
        self.assertEqual(out["body_MB_s"], 2)
        self.assertEqual(out["native_percent"], 50)
        self.assertEqual(out["max_gap_s"], 5)
        self.assertEqual(out["max_gap_before_command"], 2)
        self.assertEqual(out["setup_locate_s"], 10)
        self.assertEqual(out["body_locate_s"], 4)
        self.assertEqual(out["max_command_s"], 1)
        self.assertEqual(out["max_command_number"], 1)
        self.assertEqual(out["max_command_offset"], 0)
        self.assertEqual(out["drain_s"], 0)
        self.assertIsNone(out["pr_between_s"])
        self.assertIsNone(out["pr_between_calls"])

    def test_fast_burst_is_reported_without_negative_excess_or_pass_verdict(self):
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (1, 1.001, "08 00 08 00 00 00"))
        out = rate.measure(data, "1:0:2:0", "read", 524288, 524288, 360)
        self.assertAlmostEqual(out["mean_budget_ms_per_command"], 1.45635556)
        self.assertEqual(out["excess_s"], 0)
        self.assertNotIn("passed", out)

    def test_reject_failed_first_body_even_if_retry_would_match(self):
        data = list(commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                             (1, 2, "08 00 08 00 00 00"),
                             (2, 3, "34 00 00 00 00 00 00 00 00 00"),
                             (3, 4, "08 00 08 00 00 00")))
        data[3] = data[3].replace("SAM_STAT_GOOD", "SAM_STAT_CHECK_CONDITION")
        with self.assertRaises(ValueError):
            rate.measure(data, "1:0:2:0", "read", 524288, 524288, 360)

    def test_refuse_unconfirmed_writes_and_incomplete_trace(self):
        start = (0, 1, "34 00 00 00 00 00 00 00 00 00")
        write = (2, 3, "0a 00 08 00 00 00")
        drain = (4, 5, "10 00 00 00 00 00")
        for trace in (commands(write, drain), commands(start, write),
                      commands(start, drain, write), commands(start, write, write, drain),
                      list(commands(start, write, drain))[:-1],
                      (s.replace("SAM_STAT_GOOD", "SAM_STAT_CHECK_CONDITION")
                       for s in commands(start, write, drain))):
            with self.assertRaises(ValueError):
                rate.measure(trace, "1:0:2:0", "write", 524288, 524288, 360)

    def test_read_stops_at_last_record_even_if_a_later_label_check_fails(self):
        data = list(commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                             (1, 3, "08 00 08 00 00 00"),
                             (4, 5, "5e 00 00 00 00 00 00 04 00 00"),
                             (6, 8, "08 00 08 00 00 00"),
                             (22, 30, "08 00 01 00 00 00")))
        data[-1] = data[-1].replace("SAM_STAT_GOOD", "SAM_STAT_CHECK_CONDITION")
        out = rate.measure(data, "1:0:2:0", "read", 524288, 1048576, 360)
        self.assertEqual(out["elapsed_s"], 7)
        self.assertEqual(out["body_commands_s"], 4)
        self.assertEqual(out["between_commands_s"], 3)
        self.assertEqual(out["pr_between_s"], 1)
        self.assertEqual(out["pr_between_calls"], 1)

    def test_body_barrier_excludes_later_checkpoint(self):
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (1, 2, "0a 00 08 00 00 00"),
                        (2, 4, "10 00 00 00 00 00"),
                        (5, 6, "10 01 00 00 01 00"),
                        (6, 7, "0a 00 00 01 00 00"),
                        (7, 8, "10 00 00 00 01 00"),
                        (8, 9, "10 00 00 00 00 00"),
                        (9, 11, "8d 01 00 00 00 00 00 01 00 00 00 00 00 36 00 00"))
        out = rate.measure(data, "1:0:2:0", "write", 524288, 524288, 360)
        self.assertEqual(out["elapsed_s"], 3)
        self.assertEqual(out["barrier_calls"], 1)
        self.assertEqual(out["filemark_calls"], 0)
        self.assertEqual(out["mam_calls"], 0)
        self.assertEqual(out["mam_s"], 0)

    def test_legacy_write_includes_index_and_between_batch_attributes(self):
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (1, 2, "0a 00 08 00 00 00"),
                        (2, 3, "10 01 00 00 01 00"),
                        (3, 4, "0a 00 00 01 00 00"),
                        (4, 5, "10 00 00 00 01 00"),
                        (5, 6, "10 00 00 00 00 00"),
                        (6, 8, "8c 00 00 00 00 00 00 00 00 09 00 00 00 20 00 00"),
                        (8, 9, "8d 01 00 00 00 00 00 01 00 00 00 00 00 36 00 00"),
                        (9, 10, "0a 00 08 00 00 00"),
                        (10, 11, "10 00 00 00 00 00"))
        out = rate.measure(data, "1:0:2:0", "write", 524288, 1048576, 360)
        self.assertEqual(out["elapsed_s"], 10)
        self.assertEqual(out["barrier_calls"], 2)
        self.assertEqual(out["filemark_calls"], 2)
        self.assertEqual(out["mam_calls"], 2)
        self.assertEqual(out["mam_s"], 3)


    def test_reject_truncated_cdb_and_missing_completion_status(self):
        position = "34 00 00 00 00 00 00 00 00 00"
        read = "08 00 08 00 00 00"
        truncated = commands((0, 1, "34"), (1, 2, read))
        missing_result = list(commands((0, 1, "00 00 00 00 00 00"),
                                       (1, 2, position), (2, 3, read)))
        missing_result[1] = missing_result[1].split(" result=")[0]
        for trace in (truncated, missing_result):
            with self.assertRaises(ValueError):
                rate.measure(trace, "1:0:2:0", "read", 524288, 524288, 360)

    def test_require_fresh_position_after_motion_or_immediate_locate(self):
        position = "34 00 00 00 00 00 00 00 00 00"
        read = "08 00 08 00 00 00"
        for motion in ("01 00 00 00 00 00", "11 00 00 00 00 00",
                       "1b 00 00 00 01 00",
                       "92 01 00 01 00 00 00 00 00 00 00 02 00 00 00 00"):
            with self.assertRaises(ValueError):
                rate.measure(commands((0, 1, position), (2, 3, motion), (4, 5, read)),
                             "1:0:2:0", "read", 524288, 524288, 360)
            confirmed = commands((0, 1, position), (2, 3, motion),
                                 (3, 4, position), (4, 5, read))
            self.assertEqual(rate.measure(confirmed, "1:0:2:0", "read",
                                          524288, 524288, 360)["elapsed_s"], 1)

    def test_reject_media_change_before_write_barrier(self):
        data = commands((0, 1, "34 00 00 00 00 00 00 00 00 00"),
                        (1, 2, "0a 00 08 00 00 00"),
                        (2, 3, "1b 00 00 00 00 00"),
                        (3, 4, "1b 00 00 00 01 00"),
                        (4, 5, "10 00 00 00 00 00"))
        with self.assertRaises(ValueError):
            rate.measure(data, "1:0:2:0", "write", 524288, 524288, 360)


    def test_nonbody_read_requires_new_position_before_first_body(self):
        position = "34 00 00 00 00 00 00 00 00 00"
        index = "08 00 00 01 00 00"
        read = "08 00 08 00 00 00"
        with self.assertRaises(ValueError):
            rate.measure(commands((0, 1, position), (2, 10, index), (11, 12, read)),
                         "1:0:2:0", "read", 524288, 524288, 360)
        trace = commands((0, 1, position), (2, 10, index), (10, 11, position), (11, 12, read))
        self.assertEqual(rate.measure(trace, "1:0:2:0", "read",
                                     524288, 524288, 360)["elapsed_s"], 1)
