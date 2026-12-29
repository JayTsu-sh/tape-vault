#!/usr/bin/env python3
"""真实带库 S3 性能采样。只执行指定轮次，不自动重试、覆盖或删除对象。"""
import argparse
import csv
import hashlib
import http.client
import json
import math
import multiprocessing as mp
import os
from pathlib import Path
import re
import shutil
import statistics
import sys
import tempfile
import time
from urllib.parse import urlsplit
import uuid

MIB = 1 << 20
# 总 GiB、对象数、对应写入组。R-03 为同对象 16 个区间。
CASES = {
    "W-01": (2, 1, None), "W-02": (2, 16, None),
    "R-01": (2, 1, "W-01"), "R-02": (2, 16, "W-02"),
    "R-03": (2, 1, "W-01"),
}
BASE = {"W-02": "W-01", "R-02": "R-01"}


def require(ok, message):
    if not ok:
        raise ValueError(message)


def save(path, data, *, replace=False):
    # Publish only closed files. Hard links preserve exclusive sample creation.
    tmp = path.with_name(f".{path.name}.{uuid.uuid4().hex}.tmp")
    try:
        with tmp.open("x", encoding="utf8") as out:
            json.dump(data, out, ensure_ascii=False, indent=2, allow_nan=False)
            out.flush()
            os.fsync(out.fileno())
        if replace:
            os.replace(tmp, path)
        else:
            os.link(tmp, path)
    finally:
        tmp.unlink(missing_ok=True)


def load(path):
    return json.loads(path.read_text(encoding="utf8"))


def blocks(stream, size):
    while size:
        chunk = stream.read(min(MIB, size))
        require(chunk, "正文提前结束")
        size -= len(chunk)
        yield chunk


def prepare(root, size):
    root.mkdir(parents=True, exist_ok=False)
    whole = hashlib.sha256()
    parts = []
    with (root / "source.bin").open("xb") as out:
        for _ in range(16):
            digest = hashlib.sha256()
            left = size // 16
            while left:
                data = os.urandom(min(MIB, left))
                out.write(data)
                whole.update(data)
                digest.update(data)
                left -= len(data)
            parts.append(digest.hexdigest())
    save(root / "manifest.json", dict(size=size, sha256=whole.hexdigest(), parts=parts))


def check_dataset(manifest, case, size, sha256):
    gib, _, _ = CASES[case]
    require(type(size) is int and size > 0 and size == gib * 1024 * MIB,
            "数据集大小与用例不符")
    require(isinstance(sha256, str) and re.fullmatch(r"[0-9a-f]{64}", sha256)
            and manifest["size"] == size and manifest["sha256"] == sha256,
            "样本与原件清单不符")


def matches_source(source, *, case, label, endpoint, bucket, size, sha256):
    return (source.get("ok") is True
            and all(source.get(key) == value for key, value in
                    dict(case=case, label=label, endpoint=endpoint, bucket=bucket,
                         size=size, sha256=sha256).items()))


def worker(job, gate, start, folder, timeout):
    result = dict(job)
    try:
        url = urlsplit(job["endpoint"])
        cls = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
        conn = cls(url.hostname, url.port, timeout=timeout)
        writing = job["case"].startswith("W")
        length = job["length"]
        headers = {}
        if writing:
            headers.update({"If-None-Match": "*", "Content-Length": str(length),
                            "x-amz-content-sha256": job["sha256"]})
        else:
            headers["If-Match"] = job["etag"]
        if job["case"] == "R-03":
            lo = job["offset"]
            hi = lo + length - 1
            headers["Range"] = f"bytes={lo}-{hi}"
        with open(job["file"], "rb" if writing else "xb") as stream:
            if writing:
                stream.seek(job["offset"])
            gate.wait(120)
            require(start.wait(120), "未收到启动信号")
            result["begin_ns"] = time.monotonic_ns()
            result["utc_ns"] = time.time_ns()
            conn.request("PUT" if writing else "GET", job["path"],
                         blocks(stream, length) if writing else None, headers)
            response = conn.getresponse()
            result.update(status=response.status, request_id=response.getheader("x-amz-request-id"),
                          etag=response.getheader("ETag"))
            require(response.status == (206 if "Range" in headers else 200),
                    f"HTTP {response.status}")
            require(result["etag"] and (writing or result["etag"] == job["etag"]), "ETag 不符")
            if "Range" in headers:
                cr = response.getheader("Content-Range")
                result["content_range"] = cr
                require(cr == f"bytes {lo}-{hi}/{length * 16}", "Content-Range 不符")
            if writing:
                response.read()
            else:
                declared = response.headers.get_all("Content-Length", [])
                if declared:
                    require(len(declared) == 1 and re.fullmatch(r"[0-9]+", declared[0])
                            and int(declared[0]) == length, "响应 Content-Length 与预期不符")
                for data in blocks(response, length):
                    stream.write(data)
                require(not response.read(1), "响应过长")
                stream.flush()
            result["end_ns"] = time.monotonic_ns()
            result["finish_utc_ns"] = time.time_ns()
            conn.close()
    except Exception as exc:
        result["error"] = repr(exc)
        gate.abort()
    finally:
        save(folder / f"worker-{job['index']:02}.json", result)


def launch(jobs, folder, timeout):
    ctx = mp.get_context("spawn")
    gate = ctx.Barrier(len(jobs) + 1)
    start = ctx.Event()
    children = []
    try:
        for job in jobs:
            proc = ctx.Process(target=worker, args=(job, gate, start, folder, timeout))
            proc.start()
            children.append(proc)
        gate.wait(120)
        t0 = time.monotonic_ns()
        start.set()
        for proc in children:
            proc.join()
        require(all(p.exitcode == 0 for p in children), "子进程异常退出")
    finally:
        gate.abort()
        for proc in children:
            proc.join()
    return t0, [load(folder / f"worker-{j['index']:02}.json") for j in jobs]


def run(root, case, label, endpoint, bucket, timeout, write=False, source=None):
    url = urlsplit(endpoint)
    require(url.scheme in ("http", "https") and url.hostname and url.username is None
            and not url.query and not url.fragment and url.path in ("", "/"), "需要匿名 S3 根地址")
    endpoint = endpoint.rstrip("/")
    require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9.-]*", bucket), "桶名无效")
    require(re.fullmatch(r"[a-zA-Z0-9_-]+", label), "轮次名无效")
    manifest = load(root / "manifest.json")
    size = manifest["size"]
    _, objects, parent = CASES[case]
    check_dataset(manifest, case, size, manifest["sha256"])
    count = 16 if case == "R-03" else objects
    length = size // count
    if parent:
        require(source and not write and re.fullmatch(r"[a-zA-Z0-9_-]+", source), "请指定来源轮次")
        origin = root / f"{parent}-{source}"
        prev = load(origin / "result.json")
        require(matches_source(prev, case=parent, label=source, endpoint=endpoint,
                               bucket=bucket, size=size, sha256=manifest["sha256"]),
                "写入来源不匹配")
        original_plan = load(origin / "plan.json")
        require(all(original_plan[k] == prev[k] for k in
                    ("case", "label", "endpoint", "bucket", "size", "sha256")), "来源计划不符")
        check_objects(origin, original_plan, prev, manifest)
        require(shutil.disk_usage(root).free > size, "下载空间不足")
    else:
        require(write and not source, "写入需要 --allow-write，且不能指定来源")
        require((root / "source.bin").stat().st_size == size, "源文件长度异常")
    folder = root / f"{case}-{label}"
    folder.mkdir()
    prefix = "perf-" + uuid.uuid4().hex
    result = dict(case=case, label=label, source=source, endpoint=endpoint, bucket=bucket,
                  size=size, sha256=manifest["sha256"], ok=False)
    with tempfile.TemporaryDirectory(dir=folder) as temp:
        jobs = []
        for i in range(count):
            old = prev["workers"][i % objects] if parent else None
            jobs.append(dict(index=i, case=case, endpoint=endpoint, length=length, offset=i * length,
                             sha256=manifest["sha256"] if count == 1 else manifest["parts"][i],
                             path=old["path"] if old else f"/{bucket}/{prefix}-{i:02}.bin",
                             etag=old["etag"] if old else None,
                             file=str(Path(temp) / str(i) if parent else root / "source.bin")))
        save(folder / "plan.json", dict(result, jobs=jobs))
        try:
            t0, workers = launch(jobs, folder, timeout)
            result.update(start_ns=t0, workers=workers)
            require(not any("error" in w for w in workers), "存在失败请求，查看 worker 文件")
            elapsed = (max(w["end_ns"] for w in workers) - t0) / 1e9
            result.update(seconds=elapsed, client_mib_s=size / MIB / elapsed,
                          overlap=max(w["begin_ns"] for w in workers) < min(w["end_ns"] for w in workers))
            if parent:
                whole = hashlib.sha256()
                for job in jobs:
                    digest = hashlib.sha256()
                    with open(job["file"], "rb") as stream:
                        for data in blocks(stream, length):
                            digest.update(data)
                            whole.update(data)
                    require(digest.hexdigest() == job["sha256"], f"分段校验失败 {job['index']}")
                require(whole.hexdigest() == manifest["sha256"], "完整正文校验失败")
            result["ok"] = True
        except Exception as exc:
            result["error"] = repr(exc)
            raise
        finally:
            save(folder / "result.json", result)
    print(folder, round(result["client_mib_s"], 2), "MiB/s，客户端采样完成，待核对设备及业务证据")


def check_objects(folder, plan, result, manifest):
    case = plan["case"]
    _, objects, parent = CASES[case]
    ranged = case == "R-03"
    count = 16 if ranged else objects
    jobs, workers = plan["jobs"], result["workers"]
    require(isinstance(jobs, list) and isinstance(workers, list)
            and len(jobs) == len(workers) == count, "请求或响应数量不符")
    if count > 1:
        parts = manifest["parts"]
        require(isinstance(parts, list) and len(parts) == count and
                all(isinstance(h, str) and re.fullmatch("[0-9a-f]{64}", h) for h in parts),
                "分段摘要清单无效")
    length = plan["size"] // count
    paths = set()
    for i, (job, worker) in enumerate(zip(jobs, workers)):
        path, tag = worker["path"], worker["etag"]
        require(isinstance(path, str) and path.startswith("/"+plan["bucket"]+"/")
                and isinstance(tag, str) and tag.strip() and "error" not in worker,
                f"对象 {i} 路径、版本或响应无效")
        paths.add(path)
        expected = dict(index=i, case=case, endpoint=plan["endpoint"], path=path,
                        offset=i*length, length=length,
                        sha256=parts[i] if count > 1 else plan["sha256"])
        for record in (job, worker):
            require(all(type(record[k]) is type(v) and record[k] == v
                        for k, v in expected.items()), f"对象 {i} 计划或响应错配")
        require(job["etag"] == (tag if parent else None)
                and worker["status"] == (206 if ranged else 200)
                and load(folder / f"worker-{i:02}.json") == worker,
                f"对象 {i} 版本或原始响应不符")
        if ranged:
            span = f"bytes {i*length}-{(i+1)*length-1}/{plan['size']}"
            require(worker["content_range"] == span, f"区间 {i} 未准确覆盖")
    require(len(paths) == objects, "对象路径重复或区间跨对象")


def check_windows(proof):
    for key in ("device", "business"):
        if key in proof:
            begin, end = proof[key]
            require(type(begin) is int and type(end) is int and 0 <= begin < end,
                    "证据时间戳无效")
    if "device" in proof and "business" in proof:
        clock = proof.get("clock")
        require(clock in ("same", "aligned"), "双窗口须注明同一时基或已校时")
        error = proof.get("error_ns", 0 if clock == "same" else None)
        require(type(error) is int and error >= 0 and (clock == "aligned" or error == 0),
                "校时误差无效")
        start, end = proof["business"]
        first, last = proof["device"]
        require(start <= first + error and last <= end + error, "设备传输超出业务窗口")


def read_round(folder, case, label):
    identity = ("case", "label", "source", "endpoint", "bucket", "size", "sha256")
    plan = load(folder / "plan.json")
    require(plan["case"] == case and plan["label"] == label, "计划与目录不符")
    require(all(isinstance(plan[k], str) and plan[k].strip()
                for k in ("endpoint", "bucket", "sha256")), "计划字段无效")
    manifest = load(folder.parent / "manifest.json")
    check_dataset(manifest, case, plan["size"], plan["sha256"])
    require(isinstance(plan["source"], str) and re.fullmatch(r"[a-zA-Z0-9_-]+", plan["source"])
            if CASES[case][2] else plan["source"] is None, "来源轮次无效")
    result = folder / "result.json"
    if not result.exists():
        return dict(plan, ok=False)
    r = load(result)
    require(all(type(r[k]) is type(plan[k]) and r[k] == plan[k] for k in identity),
            "结果与计划不符")
    require(type(r["ok"]) is bool, "结果状态无效")
    r.pop("proof", None)
    if r["ok"]:
        check_objects(folder, plan, r, manifest)
        rate = r["client_mib_s"]
        require(type(rate) in (float, int) and math.isfinite(rate) and rate > 0
                and type(r["overlap"]) is bool, "客户端指标无效")
        evidence = folder / "evidence.json"
        if evidence.exists():
            proof = load(evidence)
            require(isinstance(proof, dict) and proof.get("confirmed") is True
                    and isinstance(proof.get("reference"), str) and proof["reference"].strip(),
                    "证据未确认")
            require("device" in proof or "business" in proof, "缺少计时窗口")
            check_windows(proof)
            r["proof"] = proof
    return r


def report(root):
    samples = []
    for folder in sorted(root.iterdir()):
        case = next((key for key in CASES if folder.name.startswith(key + "-")), None)
        if not folder.is_dir() or case is None:
            continue
        label = folder.name[len(case)+1:]
        try:
            info = read_round(folder, case, label)
        except (OSError, ValueError, KeyError, TypeError, OverflowError, RecursionError) as exc:
            info = dict(case=case, label=label, source=None, endpoint="", bucket="", ok=False,
                        problem=f"异常样本 {folder.name} · {exc}")
        samples.append((folder, info))
    by_round = {(r["case"], r["label"]): r for _, r in samples}
    for folder, r in samples:
        parent = CASES[r["case"]][2]
        if not (r["ok"] and parent):
            continue
        source = by_round.get((parent, r["source"]), {})
        if not matches_source(source, case=parent, label=r["source"], endpoint=r["endpoint"],
                              bucket=r["bucket"], size=r["size"], sha256=r["sha256"]):
            r.update(ok=False, problem=f"异常样本 {folder.name} · 写入来源不匹配")
            continue
        written = source["workers"]
        for i, read in enumerate(r["workers"]):
            original = written[0 if r["case"] == "R-03" else i]
            if (read["path"], read["etag"]) != (original["path"], original["etag"]):
                r.update(ok=False, problem=f"异常样本 {folder.name} · 对象 {i} 与原写入不符")
                break
    verified = {(BASE_READ[r["case"]], r["source"], r["endpoint"], r["bucket"],
                 r["size"], r["sha256"])
                for _, r in samples if r["ok"] and r["case"] in BASE_READ}
    rows = []
    for folder, r in samples:
        case = r["case"]
        row = dict(case=case, label=r["label"], source=r["source"], endpoint=r["endpoint"],
                   bucket=r["bucket"], size=r.get("size"), sha256=r.get("sha256"),
                   client_mib_s=r.get("client_mib_s"), device_mib_s=None,
                   business_mib_s=None, evidence="", state=r.get("problem","失败或未完成"))
        rows.append(row)
        if not r["ok"]:
            continue
        if not r["overlap"]:
            row["state"] = "未命中并发"
            continue
        if case.startswith("W") and (case, r["label"], r["endpoint"], r["bucket"],
                                      r["size"], r["sha256"]) not in verified:
            row["state"] = "待完整读回"
            continue
        proof = r.get("proof")
        row["state"] = "待补证"
        if proof:
            row["evidence"] = proof["reference"]
            for metric in ("device", "business"):
                if metric in proof:
                    begin, end = proof[metric]
                    row[metric + "_mib_s"] = r["size"] / MIB * 1e9 / (end - begin)
            if row["device_mib_s"] and row["business_mib_s"]:
                row["state"] = "证据已登记"
    require(rows, "没有样本")
    with (root / "samples.csv").open("w", encoding="utf-8-sig", newline="") as out:
        writer = csv.DictWriter(out, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)
    stats = {}
    for case in CASES:
        series = [r for r in rows if r["case"] == case and r["label"] != "warmup"]
        if not series:
            continue
        same = len({(r["endpoint"], r["bucket"]) for r in series}) == 1
        group = stats[case] = {"rounds": len(series), "same_target": same}
        group["invalid"] = [r["label"] for r in series if r["state"].startswith("异常样本")]
        for key in ("client_mib_s", "device_mib_s", "business_mib_s"):
            values = [r[key] for r in series if r[key] and r["state"] in ("待补证", "证据已登记")]
            if same and len(values) == len(series):
                group[key] = dict(mean=statistics.mean(values), median=statistics.median(values))
    for case, base in BASE.items():
        a, b = stats.get(case, {}), stats.get(base, {})
        def pairing(round_case):
            return {(r["label"], r["source"], r["endpoint"], r["bucket"], r["size"], r["sha256"])
                    for r in rows if r["case"] == round_case and r["label"] != "warmup"}
        targets, baseline = pairing(case), pairing(base)
        if (targets == baseline and a.get("rounds", 0) >= 5
                and "business_mib_s" in a and "business_mib_s" in b):
            a["business_ratio"] = a["business_mib_s"]["median"] / b["business_mib_s"]["median"]
    save(root / "summary.json", stats, replace=True)
    print(root / "samples.csv", root / "summary.json")


BASE_READ = {case: vals[2] for case, vals in CASES.items() if vals[2] and case != "R-03"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    prep = sub.add_parser("prepare", help="创建一份不可压缩特征的随机源文件")
    prep.add_argument("root", type=Path)
    prep.add_argument("--gib", type=int, choices=(2,), default=2)
    sample = sub.add_parser("run", help="执行一个用例的一轮")
    sample.add_argument("root", type=Path)
    sample.add_argument("case", choices=CASES)
    sample.add_argument("label")
    sample.add_argument("--endpoint", required=True)
    sample.add_argument("--bucket", required=True)
    sample.add_argument("--source", help="读取时指定对应写入轮次")
    sample.add_argument("--timeout", type=int, default=3600, help="套接字单次等待秒数")
    sample.add_argument("--allow-write", dest="write", action="store_true")
    sub.add_parser("report", help="输出轮次明细与统计").add_argument("root", type=Path)
    args = vars(parser.parse_args())
    action = args.pop("action")
    if action == "prepare":
        prepare(args["root"], args["gib"] * 1024 * MIB)
    elif action == "run":
        run(**args)
    else:
        report(**args)


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        sys.exit(f"执行未完成，保留原记录并先核对操作结果。{exc!r}")
