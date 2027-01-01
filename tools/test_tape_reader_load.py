"""回放两个完整装载周期，读卷样本本身不能授予跳读权限。"""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from test_tape_unload_audit import trace
import tape_reader_load as reader


def sample(drive, tape):
    # One serialized, read-only controlled sample on the PR holder.
    pr = ("5e030000000000040000", "ab"*32)
    log = ("4d005400000000100000", f"1400001000000304{drive:08x}000c030400000004")
    vci = ("080c00004608000000000000002700000000000000510000000000000005002b4c54465300"
           + b"bcdacafe-1234-4321-abcd-ef1234567890".hex() + "0001")
    ids = "0400810008" + b"ACME    ".hex() + "0401810020" + b"ID012345".ljust(32).hex() + vci
    vcr = "000980000400000027"

    def mam(first, data):
        return f"8c00000000000000{first:04x}000010000000", f"{len(data)//2:08x}" + data

    return [pr, log, mam(3, f"0003800008{tape:016x}" + vcr + ids),
            mam(0x400, ids), mam(9, vcr + ids), log, pr]


class ReaderLoads(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        self.path = Path(root.name)

    def cycle(self, at, drive, tape, extra=None):
        rows, events = [], []

        def issue(t, tid, cdb):
            raw = bytes.fromhex(cdb).hex(" ")
            events.extend([(t, "start", tid, raw), (t+.002, "done", 0, raw)])

        issue(at, 10, "1b0000000100")
        issue(at+.1, 10, "92020000000000000000000200000000")
        issue(at+.2, 10, "080001000000")
        issue(at+.3, 10, "92020001000000000000002300000000")
        sense, select = "5a003f00000000001000", "55100000000000001000"
        for i, mode in enumerate((sense, select, sense)):
            issue(at+.32+i*.01, 10, mode)
        for batch in range(4):
            issue(at+.4+.01*batch, 10, "080100000400")
        issue(at+.5, 10, select)
        issue(at+.51, 10, sense)
        if extra:
            issue(at+.6, 40, extra)
        for i, (raw, data) in enumerate(sample(drive, tape)*2, 1):
            t = at + i
            tid = at*100 + i
            issue(t, tid, raw)
            size = 56 if raw.startswith("5e") else len(data)//2
            rows.append(dict(cdb=raw, tid=tid, start=t*10**9-100_000, end=t*10**9+3_000_000,
                             rc=0, status=f"SCSI Status: Good \n\nWriting {size} bytes of data to stdout\n",
                             data=data))
        issue(at+14.2, 10, "92020000000000000000000200000000")
        issue(at+14.3, 10, "080001000000")
        issue(at+15, 10, "1b0000000000")
        cap, log = self.path/f"{at}.jsonl", self.path/f"{at}.trace"
        cap.write_text("\n".join(json.dumps(row) for row in rows))
        log.write_text("\n".join(trace(events)))
        return cap, log

    def test_same_volume_reloaded_with_constant_vcr(self):
        result = reader.compare("5:0:0:0", self.cycle(1, 510, 42), self.cycle(20, 511, 43))
        self.assertEqual(result["drive_load_delta"], 1)
        self.assertEqual(result["medium_load_delta"], 1)
        self.assertEqual(result["ip_generation"], 81)
        self.assertFalse(result["authorization"])

    def test_reject_writes_and_unattributed_motion(self):
        for extra in ("0a0000000100", "100000000100", "010000000000", "8d0100000000000000000000004f0000"):
            with self.subTest(extra=extra), self.assertRaises(ValueError):
                reader.compare("5:0:0:0", self.cycle(1, 11, 2, extra), self.cycle(20, 12, 3))

    def test_unchanged_counters_are_reported_without_granting_authority(self):
        result = reader.compare("5:0:0:0", self.cycle(1, 11, 2), self.cycle(20, 11, 2))
        self.assertEqual((result["drive_load_delta"], result["medium_load_delta"]), (0, 0))
        self.assertFalse(result["authorization"])

    def test_reject_conflicting_telemetry_and_invalid_layout(self):
        first = self.cycle(1, 11, 2)
        second = self.cycle(20, 12, 3)
        original = second[0].read_text()
        first_vendor = "0400810008" + b"ACME    ".hex()
        first_serial = "0401810020" + b"ID012345".ljust(32).hex()
        for bad in (original.replace(first_vendor + first_serial, first_serial + first_vendor, 1),
                    original.replace("000c0304", "00000304", 1),
                    original.replace("000c0304", "000c0308", 1),
                    original.replace("14000010", "14000011", 1),
                    original.replace("000003040000000c", "000003040000000d", 1),
                    original.replace("000980000400000027", "000980000400000028", 1),
                    original.replace("0003800008", "0003800018", 1),
                    original.replace("0003800008", "0003000008", 1),
                    original.replace("0401810020", "0401810010", 1),
                    original.replace("0000000000000051", "0000000000000052"),
                    original.replace("49443031", "49443032"),
                    original.replace("ab"*32, "bb"*32, 1),
                    original.replace("Writing 56", "Writing 55", 1),
                    original.replace('"tid": 2001', '"tid": 2000', 1),
                    original.replace('"rc": 0', '"rc": 6', 1),
                    original[:-1]):
            self.assertNotEqual(bad, original)
            second[0].write_text(bad)
            with self.assertRaises(ValueError):
                reader.compare("5:0:0:0", first, second)

    def test_reject_counter_saturation_replay_or_wrong_path(self):
        first = self.cycle(1, 11, 2)
        for drive, tape in [(0, 3), (12, 0), (0xffffffff, 3), (12, 0xffffffffffffffff)]:
            with self.subTest(drive=drive, tape=tape), self.assertRaises(ValueError):
                reader.compare("5:0:0:0", first, self.cycle(20, drive, tape))
        second = self.cycle(20, 12, 3)
        for before, after in ((first, first), (second, first), (first, (second[0], first[1]))):
            with self.assertRaises(ValueError):
                reader.compare("5:0:0:0", before, after)
        with self.assertRaises(ValueError):
            reader.compare("5:0:1:0", first, second)

    def test_label_check_conditions_remain_visible_for_sense_review(self):
        first = self.cycle(1, 11, 2)
        second = self.cycle(20, 12, 3)
        lines = first[1].read_text().splitlines()
        first[1].write_text("\n".join(
            line.replace(reader.GOOD, reader.CHECK) if "raw=08 00 01 00 00 00" in line else line
            for line in lines))
        result = reader.compare("5:0:0:0", first, second)
        self.assertEqual(result["label_read_status"], [[reader.CHECK]*2, [reader.GOOD]*2])
        self.assertEqual(result["label_read_checks"], [2, 0])

    def test_reject_repeated_keys(self):
        first = self.cycle(1, 11, 2)
        first[0].write_text(first[0].read_text().replace('"rc": 0', '"rc": 6, "rc": 0', 1))
        with self.assertRaises(ValueError):
            reader.compare("5:0:0:0", first, self.cycle(20, 12, 3))

    def test_reject_foreign_write_even_before_load(self):
        first = self.cycle(1, 11, 2)
        lines = first[1].read_text().splitlines()
        added = list(trace([(.2, "start", 99, "0a 00 00 00 01 00"),
                            (.3, "done", 0, "0a 00 00 00 01 00")]))[1:]
        lines[0] = lines[0].replace(f"{len(lines)-1}/{len(lines)-1}", f"{len(lines)+1}/{len(lines)+1}")
        first[1].write_text("\n".join(lines[:1] + added + lines[1:]))
        with self.assertRaises(ValueError):
            reader.compare("5:0:0:0", first, self.cycle(20, 12, 3))

    def test_cli_requires_both_samples_and_explains_order_in_chinese(self):
        cli = [sys.executable, "-B", reader.__file__]
        usage = "H:C:T:L 首次.jsonl 首次.trace 重装.jsonl 重装.trace"
        help_text = subprocess.run([*cli, "--help"], check=True, capture_output=True, text=True)
        self.assertIn(usage, help_text.stdout)
        missing = subprocess.run([*cli, "5:0:0:0", "a", "b"], capture_output=True, text=True)
        self.assertEqual(missing.returncode, 2)
        self.assertEqual(missing.stdout, "")
        self.assertIn("需要驱动器地址和两轮采集文件", missing.stderr)
        self.assertIn(usage, missing.stderr)
