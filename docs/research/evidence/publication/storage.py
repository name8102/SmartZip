#!/usr/bin/env python3
"""SmartZip paired measurements in private temporary dirs (macOS/Linux)."""
import argparse
import ctypes
import json
import os
from pathlib import Path
import plistlib
import random
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
import zipfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("baseline", type=lambda p: Path(p).resolve())
parser.add_argument("updated", type=lambda p: Path(p).resolve())
parser.add_argument("--single", action="store_true", help="only measure updated binary")
parser.add_argument("--source", type=Path, required=True)
parser.add_argument("--dest", type=Path)
parser.add_argument("--device", action="append", default=[])
parser.add_argument("--nfs", type=Path, action="append", default=[], help="NFS mount to sample (repeatable)")
parser.add_argument("--samples", type=int, default=3)
parser.add_argument("--small-count", type=int, default=3000)
parser.add_argument("--timeout", type=float, default=90)
parser.add_argument("--cases", default="small,plain,reuse,rewrite,medium,store,solid,password,batch")
parser.add_argument("--cold", action="store_true", help="Linux: evict only the fixture archive pages, best effort")
parser.add_argument("--sync-data", action="store_true", help="separately fsync output files >= 1 MiB on last pair")
parser.add_argument("--trace", action="store_true", help="Linux: separate syscall totals on small workload")
parser.add_argument("--publish", action="store_true", help="measure synthetic publication syscalls")
parser.add_argument("--slots", type=int, nargs="+", help="batch only; experimental variant must support the slots knob")
args = parser.parse_args()
args.source = args.source.resolve()
if args.dest: args.dest = args.dest.resolve()

def meter():
    result = {}
    if sys.platform == "darwin" and args.device:
        drivers = plistlib.loads(subprocess.check_output(["ioreg", "-a", "-r", "-l", "-c", "IOBlockStorageDriver", "-d", "2"]))
        for driver in drivers:
            for media in driver.get("IORegistryEntryChildren", []):
                name = media.get("BSD Name")
                if name in args.device:
                    stats = driver["Statistics"]
                    result[name] = (stats["Bytes (Read)"], stats["Bytes (Write)"])
        if set(args.device) != result.keys():
            raise ValueError(f"missing IOBlockStorageDriver: {args.device}, found {list(result)}")
        return result
    for device in args.device:
        fields = list(map(int, Path(f"/sys/class/block/{device}/stat").read_text().split()))
        result[device] = (fields[2] * 512, fields[6] * 512)
    for mount in args.nfs:
        prefix = "" if len(args.nfs) == 1 else str(mount) + ":"
        entries = Path("/proc/self/mountstats").read_text().split("\ndevice ")
        for item in entries:
            if f" mounted on {mount} with fstype nfs" in item:
                counters = re.search(r"(?m)^\s*bytes:[ \t]+(\d+(?:[ \t]+\d+)*)", item)
                if counters:
                    result[prefix + "nfs"] = list(map(int, counters[1].split()))
                    for op in re.finditer(r"(?m)^\s*([A-Z][A-Z0-9_]+):[ \t]+(\d+(?:[ \t]+\d+){7,})", item):
                        v = list(map(int, op[2].split()))
                        result[prefix + "rpc_" + op[1]] = [v[0], v[6], v[7]]  # operations, cumulative RTT and execution ms
                    break
    return result

def delta(a, b):
    return {k: [y-x for x,y in zip(a[k], b[k])] for k in sorted(a.keys() & b.keys()) if a[k] != b[k]}

def warm_up(path):
    with path.open('rb') as f:
        if args.cold:
            os.fsync(f.fileno())
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        else:
            while f.read(1024*1024):
                pass

def command(binary, inputs, output, options):
    split = options.index("--password") if "--password" in options else len(options)
    return [binary, "--no-config", "--stateless", *options[:split],
            "extract", *inputs, *options[split:], "--layout", "raw", "--output", output, "--json"]

def environment(binary, slots=None):
    env = os.environ.copy()
    env["SMARTZIP_ARCHIVE_WORKER"] = str(binary.with_name("smartzip-archive-worker"))
    if slots is not None:
        env["SMARTZIP_EXPERIMENT_DEVICE_SLOTS"] = str(slots)
    return env

def timed(cmd, env):
    prefix = ["/usr/bin/time", "-lp"] if sys.platform == "darwin" else [
        shutil.which("time") or "/usr/bin/time", "-f", "%U %S %M %I %O"]
    before = meter()
    start = time.perf_counter()
    process = subprocess.Popen([*prefix, *cmd], env=env, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True)
    try:
        stdout, stderr = process.communicate(timeout=args.timeout)
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGTERM)
        process.wait()
        raise
    if process.returncode:
        raise RuntimeError(f"{process.returncode=} {stderr=} {stdout[:3000]=}")
    wall = time.perf_counter() - start
    io = delta(before, meter())
    if sys.platform == "darwin":
        user = float(re.search(r"(?m)^user ([\d.]+)", stderr)[1])
        system = float(re.search(r"(?m)^sys ([\d.]+)", stderr)[1])
        rss = int(re.search(r"(\d+)\s+maximum resident set size", stderr)[1]) // 1024
        block_in = block_out = None
    else:
        user, system, rss, block_in, block_out = map(float, stderr.splitlines()[-1].split())
    data = json.loads(stdout)
    assert data["status"] == "completed", data
    row = {"wall": wall, "cpu": user+system, "rss_kib": rss, "block_ops": [block_in, block_out], "device_io": io}
    row.update({key: sum(r[key] for r in data["archive_results"]) for key in ("written", "incremental")})
    return row

def create_zip(path, count, size):
    payload = random.Random(size).randbytes(size)
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED if size < 32768 else zipfile.ZIP_STORED) as z:
        for i in range(count):
            name = "".join(chr(97 + (i // 26**j) % 26) for j in range(4))
            z.writestr(f"nested/{name}.bin", payload)

def flush_large_files(output):
    start = time.monotonic()
    io = meter()
    for file in output.rglob("*"):
        if file.is_file() and file.stat().st_size >= 1 << 20:
            with file.open('rb') as f:
                os.fsync(f.fileno())
    return {"seconds": time.monotonic()-start, "device_io": delta(io, meter())}

selected = args.cases.split(",")
result = {"host": f"{os.uname().sysname} {os.uname().machine}", "cold": args.cold, "small_count": args.small_count, "cases": {}}
with tempfile.TemporaryDirectory(prefix="sz-in-", dir=args.source) as source, \
     tempfile.TemporaryDirectory(prefix="sz-out-", dir=args.dest or args.source) as dest:
    source, dest = Path(source), Path(dest)
    small = source/"small.zip"
    if set(selected) & {"small", "plain", "reuse", "rewrite"} or args.trace:
        create_zip(small, args.small_count, 128)
    medium = source/"medium.zip"
    if "medium" in selected: create_zip(medium, 240, 64*1024)
    store = source/"large.zip"
    if "store" in selected: create_zip(store, 1, 128*1024*1024)
    opt = ["--no-recursive"]
    cases = {"small": ([small], [], args.small_count), "plain": ([small], opt, args.small_count),
             "reuse": ([small], opt, args.small_count), "rewrite": ([small], opt + ["--set", 'extraction.output.incremental="off"'], args.small_count),
             "medium": ([medium], opt, 240), "store": ([store], opt, 1)}
    if "batch" in selected:
        inputs = [source/f"batch{i}.zip" for i in range(12)]
        for p in inputs: create_zip(p, 40, 32*1024)
        cases["batch"] = (inputs, opt, 480)
    if "batchio" in selected:
        inputs = [source/f"io{i}.zip" for i in range(8)]
        for p in inputs: create_zip(p, 1, 16*1024*1024)
        cases["batchio"] = (inputs, opt, 8)
    if set(selected) & {"solid", "password"}:
        seven = shutil.which("7zz") or shutil.which("7z")
        fixture = source/"fixture"
        fixture.mkdir()
        rng = random.Random(941)
        for i in range(32):
            (fixture/f"file{i:02}").write_bytes(rng.randbytes(128*1024))
        for key, ext, flags in [("solid", "7z", ["-ms=on"]), ("password", "zip", ["-mem=AES256", "-pvalid-fixture"])]:
            if key not in selected: continue
            p = source/f"{key}.{ext}"
            inputs, count = (["file00"], 1) if key == "password" else (["."], 32)
            subprocess.run([seven, "a", *flags, p, *inputs], cwd=fixture, stdout=subprocess.DEVNULL, check=True)
            passwords = [arg for password in ([f"bad-{k}" for k in range(8)] + ["valid-fixture"])
                         for arg in ("--password", password)] if key == "password" else []
            cases[key] = ([p], opt + passwords, count)

    for name in selected:
        inputs, options, count = cases[name]
        variants = [("baseline", args.baseline, None), ("updated", args.updated, None)]
        if args.single: variants = variants[1:]
        if name in ("batch", "batchio") and args.slots:
            variants = [(f"slots-{n}", args.updated, n) for n in args.slots]
        rows = {variant: [] for variant, _, _ in variants}
        for rep in range(args.samples):
            for variant, binary, slots in (variants if rep % 2 == 0 else reversed(variants)):
                out = dest/"out"
                cmd = command(binary, inputs, out, options)
                env = environment(binary, slots)
                if name in ("reuse", "rewrite"):
                    subprocess.run(cmd, env=env, capture_output=True, check=True, timeout=90)
                for p in inputs: warm_up(p)
                row = timed(cmd, env)
                assert row["written"] + row["incremental"] == count, row
                if name in {"store", "batchio"} and args.sync_data and rep == args.samples-1:
                    row["fsync"] = flush_large_files(out)
                rows[variant].append(row)
                shutil.rmtree(out)
        result["cases"][name] = {v: {"median": statistics.median(r["wall"] for r in group), "samples": group} for v, group in rows.items()}
    if args.trace:
        result["strace"] = {}
        for variant, binary in ([("updated", args.updated)] if args.single else [("baseline", args.baseline), ("updated", args.updated)]):
            output, trace = dest/"trace-out", source/"trace.txt"
            cmd = command(binary, [small], output, [])
            subprocess.run(["strace", "-f", "-c", "-qq", "-e", "trace=%file,read,write,close,fchmod,fsync,fdatasync,getdents64", "-o", trace, *cmd],
                           env=environment(binary), stdout=subprocess.DEVNULL, check=True, timeout=90)
            result["strace"][variant] = trace.read_text()
            shutil.rmtree(output)
    if args.publish:
        libc = ctypes.CDLL(None, use_errno=True)
        if sys.platform == "darwin":
            def rename(a,b): return libc.renamex_np(os.fsencode(a), os.fsencode(b), 4)
            def rename_at(a,b,name): return libc.renameatx_np(a, os.fsencode(name), b, os.fsencode(name), 4)
        else:
            def rename(a,b): return libc.renameat2(-100, os.fsencode(a), -100, os.fsencode(b), 1)
            def rename_at(a,b,name): return libc.renameat2(a, os.fsencode(name), b, os.fsencode(name), 1)
        out, stage = dest/"publish", dest/"stage"
        out.mkdir(); stage.mkdir()
        names = [f"{i}.txt" for i in range(3000)]
        samples = []
        for rep in range(args.samples):
            start = time.monotonic()
            for name in names: (stage/name).write_bytes(b"x"*128)
            writes = time.monotonic()-start
            start = time.monotonic()
            for name in names: assert rename(stage/name, out/name) == 0, os.strerror(ctypes.get_errno())
            moves = time.monotonic()-start
            for name in names: (out/name).unlink()
            for name in names: (stage/name).write_bytes(b"x"*128)
            stage_fd, out_fd = os.open(stage, os.O_RDONLY), os.open(out, os.O_RDONLY)
            start = time.monotonic()
            for name in names: assert rename_at(stage_fd, out_fd, name) == 0, os.strerror(ctypes.get_errno())
            at_moves = time.monotonic()-start
            os.close(stage_fd); os.close(out_fd)
            for name in names: (out/name).unlink()
            start = time.monotonic()
            for name in names: (out/name).write_bytes(b"x"*128)
            direct = time.monotonic()-start
            for name in names: (out/name).unlink()
            samples.append({"create_and_write": writes, "rename_no_replace": moves,
                            "rename_with_dirfds": at_moves, "direct_without_verification": direct})
        result["publish_microbench"] = samples
print(json.dumps(result, indent=2, ensure_ascii=False))
