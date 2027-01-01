"""从命令行检查三个离线工具的中文提示和退出状态。"""
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest


def run(tool, *args):
    return subprocess.run([sys.executable, "-B", Path(__file__).with_name(tool + ".py"), *args],
                          text=True, capture_output=True)


class AuditCLI(unittest.TestCase):
    def test_help_and_argument_errors_are_in_chinese(self):
        for tool, mode in (("tape_reader_load", []), ("tape_return_report", []),
                           ("tape_unload_audit", []), ("tape_unload_audit", ["sample"]),
                           ("tape_unload_audit", ["home"])):
            with self.subTest(tool=tool, mode=mode):
                help_text = run(tool, *mode, "--help")
                self.assertEqual(help_text.returncode, 0)
                self.assertIn("用法", help_text.stdout)
                self.assertNotRegex(help_text.stdout, "usage:|arguments:|options:|show this help")
                invalid = run(tool, *mode, "--bad-option")
                self.assertEqual(invalid.returncode, 2)
                self.assertEqual(invalid.stdout, "")
                self.assertIn("用法", invalid.stderr)
                self.assertNotRegex(invalid.stderr, "usage:|error:|arguments|Traceback")

    def test_cli_points_to_an_unknown_option_or_invalid_value(self):
        for tool, args, name in (("tape_return_report", ["A1", "a", "b", "--oops"], "--oops"),
                                 ("tape_unload_audit", ["home", "--tid", "NaN"], "--tid"),
                                 ("tape_unload_audit", ["sample", "a", "--extra"], "--extra")):
            with self.subTest(tool=tool, name=name):
                failed = run(tool, *args)
                self.assertEqual(failed.returncode, 2)
                self.assertIn(name, failed.stderr.splitlines()[-1])

    def test_bad_files_report_the_evidence_error_without_echoing_the_input(self):
        with TemporaryDirectory() as root:
            sample = Path(root) / "test.move.events"
            sample.write_text("{}\n{invalid-data")
            for tool, args in (("tape_return_report", ["A2", sample, "test.csv"]),
                               ("tape_reader_load", ["1:0:0:0", sample, "b", "c", "d"]),
                               ("tape_unload_audit", ["sample", sample])):
                with self.subTest(tool=tool):
                    failed = run(tool, *args)
                    self.assertEqual(failed.returncode, 2)
                    self.assertEqual(failed.stdout, "")
                    self.assertIn("JSON", failed.stderr)
                    self.assertIn("第 2 行", failed.stderr)
                    self.assertNotRegex(failed.stderr, "invalid-data|Expecting|Traceback|error:")
            sample.write_text("{}")
            missing = run("tape_unload_audit", "sample", sample)
            self.assertIn("缺少驱动器序列号", missing.stderr)
            absent = run("tape_unload_audit", "sample", sample.with_suffix(".absent"))
            self.assertIn("本地普通文件", absent.stderr)
