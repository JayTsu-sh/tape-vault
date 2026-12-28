"""仅回环 HTTP 和小型随机数据，不访问磁带。"""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import hashlib
import json
from pathlib import Path
import shlex
import sys
from tempfile import TemporaryDirectory
import threading
import time
import unittest
from unittest.mock import patch

if __package__:
    from . import tape_performance as perf
else:
    import tape_performance as perf


class LoopbackServer(ThreadingHTTPServer):
    # Both the write and range fixtures release 16 clients together.
    request_queue_size = 32


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_PUT(self):
        data = self.rfile.read(int(self.headers["Content-Length"]))
        if (self.headers["If-None-Match"] != "*" or self.path in self.server.data
                or hashlib.sha256(data).hexdigest() != self.headers["x-amz-content-sha256"]):
            return self.send_error(412)
        self.server.data[self.path] = data
        time.sleep(.1)
        self.send_response(200)
        self.send_header("ETag", '"v1"')
        self.end_headers()

    def do_GET(self):
        if self.headers["If-Match"] != '"v1"':
            return self.send_error(412)
        data = self.server.data[self.path]
        span = self.headers.get("Range")
        time.sleep(.1)
        self.send_response(206 if span else 200)
        if span:
            start, end = map(int, span[6:].split("-"))
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
            data = data[start:end+1]
        self.send_header("ETag", '"v1"')
        self.send_header("Content-Length", str(len(data) + getattr(self.server, 'length_delta', 0)))
        self.end_headers()
        self.wfile.write(data)


DIGEST = "a" * 64
DATASET_SIZE = 2048 * perf.MIB


def round_fixture(root, case, label, *, source=None, size=DATASET_SIZE, sha256=DIGEST):
    folder = root / f"{case}-{label}"
    folder.mkdir()
    row = dict(case=case, label=label, source=source, endpoint="localhost", bucket="test",
               sha256=sha256, size=size, ok=True, overlap=True, client_mib_s=1)
    perf.save(folder / "plan.json", row)
    perf.save(folder / "result.json", row)
    return folder


class TestIO(unittest.TestCase):
    def test_documented_evidence(self):
        guide = Path(__file__).resolve().parents[1] / "operations/performance.md"
        section = guide.read_text(encoding="utf8").split("### 逐轮导入计时证据", 1)[1]
        proof = json.loads(section.split("```json", 1)[1].split("```", 1)[0])
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            perf.save(root / "manifest.json", dict(size=DATASET_SIZE, sha256=DIGEST))
            round_fixture(root, "W-02", "01")
            round_fixture(root, "R-02", "01", source="01")
            perf.save(root/"W-02-01"/"evidence.json", proof)
            perf.report(root)
            stats = perf.load(root/"summary.json")["W-02"]
            self.assertAlmostEqual(stats["device_mib_s"]["median"], 2048/7.3)
            self.assertAlmostEqual(stats["business_mib_s"]["median"], 2048/8.8)

    def test_documented_commands(self):
        """解析性能册中的命令，不执行外部命令或真实上传。"""
        root = Path(__file__).resolve().parents[1]
        card = (root / "operations/performance.md").read_text(encoding="utf8")
        cases = (root / "cases/19-performance.md").read_text(encoding="utf8")
        before, after = card.split("## 证据与判定", 1)
        self.assertIn("TOOL=docs/testing/scripts/tape_performance.py", before)
        calls = []
        for line in (before + cases + after).splitlines():
            if line.startswith('sample "$DATASET"'):
                args = ["run", *shlex.split(line)[1:], "--endpoint", "http://127.0.0.1",
                        "--bucket", "test"]
            elif line.startswith(('python3 "$TOOL" prepare ', 'python3 "$TOOL" report ')):
                args = shlex.split(line)[2:]
            else:
                continue
            with patch.object(sys, "argv", ["tape_performance.py", *args]), \
                    patch.object(perf, args[0], autospec=True) as action:
                perf.main()
                action.assert_called_once()
                if args[0] == "run":
                    opts = action.call_args.kwargs
                    case = opts["case"]
                    self.assertEqual(opts["write"], case.startswith("W"))
                    self.assertEqual(opts["source"], "$ROUND" if case.startswith("R") else None)
                    calls.append(case)
                else:
                    calls.append(args[0])
        self.assertEqual(calls, ["prepare", *perf.CASES, "report"])

    def test_ratio_requires_matched_rounds(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            perf.save(root / "manifest.json", dict(size=DATASET_SIZE, sha256=DIGEST))
            for case, elapsed in (("R-01", 9), ("R-02", 10)):
                for label in ["warmup", "01", "02", "03", "04", "05"]:
                    round_fixture(root, perf.BASE_READ[case], label)
                    folder = round_fixture(root, case, label, source=label)
                    perf.save(folder / "evidence.json",
                              dict(confirmed=True, reference="synthetic", business=[0, elapsed * 10**9]))
            perf.report(root)
            stats = perf.load(root / "summary.json")
            self.assertEqual(stats["R-01"]["rounds"], 5)
            self.assertAlmostEqual(stats["R-02"]["business_ratio"], .9)
            self.assertNotIn("device_mib_s", stats["R-02"])
            bad = root / "R-02-05" / "result.json"
            original = bad.read_bytes()
            bad.write_bytes(b'{"case":')
            perf.report(root)
            stats = perf.load(root/"summary.json")
            self.assertNotIn("business_ratio",stats["R-02"])
            self.assertEqual(stats["R-02"]["invalid"],["05"])
            self.assertIn("business_mib_s",stats["R-01"])
            bad.write_bytes(original)
            (root / "R-02-05" / "evidence.json").unlink()
            perf.report(root)
            self.assertNotIn("business_ratio", perf.load(root / "summary.json")["R-02"])

    def test_report_rejects_mismatched_dataset_and_origin(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            perf.save(root / "manifest.json", dict(size=DATASET_SIZE, sha256=DIGEST))
            for label in ("01", "02", "03", "04", "05"):
                round_fixture(root, "W-01", label)
                base = round_fixture(root, "R-01", label, source=label)
                perf.save(base / "evidence.json", dict(confirmed=True, reference="base", business=[0, 10**9]))
                sha256 = "b" * 64 if label == "02" else DIGEST
                size = DATASET_SIZE // 2 if label == "01" else DATASET_SIZE
                source = "missing" if label == "03" else label
                round_fixture(root, "W-02", label, size=size, sha256=sha256)
                other = round_fixture(root, "R-02", label, source=source, size=size, sha256=sha256)
                perf.save(other / "evidence.json", dict(confirmed=True, reference="aggregate", business=[0, 10**9]))
            perf.report(root)
            stats = perf.load(root / "summary.json")
            self.assertEqual(stats["R-02"]["invalid"], ["01", "02", "03"])
            self.assertNotIn("business_ratio", stats["R-02"])
            self.assertIn("business_mib_s", stats["R-01"])

    def test_atomic_interruption_and_exclusive_create(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "result.json"
            with patch.object(perf.json, "dump", side_effect=KeyboardInterrupt):
                with self.assertRaises(KeyboardInterrupt):
                    perf.save(path, {"ok":True})
            self.assertFalse(path.exists())
            perf.save(path, {"ok":False})
            with self.assertRaises(FileExistsError):
                perf.save(path, {"ok":True})
            self.assertFalse(perf.load(path)["ok"])

    def test_invalid_round_is_kept(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            perf.save(root / "manifest.json", dict(size=DATASET_SIZE, sha256=DIGEST))
            for label in ("01","02","03","04","05","06"):
                round_fixture(root, "W-01", label)
                folder = round_fixture(root, "R-01", label, source=label)
                if label == "06":
                    (folder / "result.json").unlink()
            for label,name in [("02","result"),("03","plan"),("04","evidence")]:
                (root/("R-01-"+label)/(name+".json")).write_text('{"bad":',encoding="utf8")
            perf.save(root/"R-01-05"/"evidence.json",dict(confirmed=True,reference="x",device=[2,1]))
            perf.report(root)
            stats = perf.load(root/"summary.json")["R-01"]
            self.assertEqual(stats["rounds"],6)
            self.assertEqual(stats["invalid"],["02","03","04","05"])
            self.assertNotIn("client_mib_s",stats)
            csv = (root/"samples.csv").read_text("utf-8-sig")
            self.assertIn("待补证",csv)
            self.assertIn("失败或未完成",csv)
            self.assertEqual((root/"R-01-02"/"result.json").read_text(), '{"bad":')

    def test_local(self):
        with TemporaryDirectory() as tmp, LoopbackServer(("127.0.0.1", 0), Handler) as server:
            server.data = {}
            threading.Thread(target=server.serve_forever, daemon=True).start()
            root = Path(tmp) / "samples"
            perf.prepare(root, perf.MIB)
            small = {k: (1/1024, n, p) for k, (_, n, p) in perf.CASES.items()}

            def sample(case, label="01", write=False, source=None):
                args = ["tape_performance.py", "run", str(root), case, label,
                        "--endpoint", f"http://127.0.0.1:{server.server_port}",
                        "--bucket", "test", "--timeout", "20"]
                if write:
                    args.append("--allow-write")
                if source:
                    args.extend(["--source", source])
                with patch.object(sys, "argv", args):
                    perf.main()

            with patch.dict(perf.CASES, small):
                with self.assertRaises(ValueError):
                    sample("W-01")
                for case in ("W-01", "W-02"):
                    sample(case, write=True)
                with self.assertRaises(FileExistsError):
                    sample("W-01", write=True)
                perf.report(root)
                self.assertIn("待完整读回", (root / "samples.csv").read_text("utf-8-sig"))
                for case in ("R-01", "R-02", "R-03"):
                    sample(case, source="01")
                perf.save(root / "R-01-01" / "evidence.json",
                          dict(confirmed=True, reference="loopback", device=[0, 10**9],
                               business=[0, 2*10**9]))
                perf.report(root)
                summary = perf.load(root / "summary.json")
                self.assertEqual(summary["R-01"]["device_mib_s"]["median"], 1)
                self.assertEqual(summary["R-01"]["business_mib_s"]["median"], .5)
                self.assertEqual(len(server.data), 17)
                server.length_delta = 1
                for case in ("R-01", "R-03"):
                    with self.assertRaises(ValueError):
                        sample(case, "truncated", source="01")
                    folder = root / f"{case}-truncated"
                    self.assertFalse(perf.load(folder / "result.json")["ok"])
                    self.assertIn("Content-Length", perf.load(folder / "worker-00.json")["error"])
                server.length_delta = 0
                path = next(iter(server.data))
                server.data[path] = bytes(len(server.data[path]))
                with self.assertRaises(ValueError):
                    sample("R-01", "corrupt", source="01")
                perf.report(root)
                self.assertNotIn("client_mib_s", perf.load(root / "summary.json")["R-01"])
            server.shutdown()


if __name__ == "__main__":
    unittest.main()
