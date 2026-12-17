#!/usr/bin/env python3
"""Compare worker read-ahead strategies with client-cold NFS sources."""
import argparse
from collections import Counter
import json
import os
from pathlib import Path
import random
import re
import shutil
import statistics
import subprocess
import tempfile
import time
import zipfile

VARIANTS = ("raw", "64k", "1m", "sequential")


def counters(mounts):
    blocks = Path("/proc/self/mountstats").read_text().split("\ndevice ")
    block, = (b for b in blocks if f" mounted on {mounts} with fstype nfs" in b)
    values = list(map(int, re.search(r"(?m)^\s*bytes:\s+([\d ]+)", block)[1].split()))
    read = list(map(int, re.search(r"(?m)^\s*READ:\s+([\d ]+)", block)[1].split()))
    return [values[0], values[4], read[0]]  # client read(), server payload, READ RPCs


def reader_trace(prefix, fixture):
    expr = re.compile(
        r"(?:read|pread64)\(\d+<" + re.escape(str(fixture)) +
        r">, .*?, (\d+)(?:, \d+)?\) = (\d+)$"
    )
    seeks = 0
    sizes = Counter()
    num_bytes = 0
    for p in prefix.parent.glob(prefix.name + ".*"):
        content = p.read_text()
        if not re.search(r'^execve\("[^"]*/smartzip-archive-worker"', content, re.M):
            continue
        for line in content.splitlines():
            if m := expr.fullmatch(line):
                sizes[int(m[1])] += 1
                num_bytes += int(m[2])
            if re.match(r"lseek\(\d+<" + re.escape(str(fixture)) + r">,", line):
                seeks += 1
    assert sizes, (prefix, fixture)
    common = sorted(sizes.items(), key=lambda item: (-item[1], item[0]))[:10]
    return {
        "common_requests_by_size": dict(common),
        "requests": sum(sizes.values()),
        "distinct_sizes": len(sizes),
        "bytes_returned": num_bytes,
        "seeks": seeks,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda p: Path(p).resolve())
    parser.add_argument("worker", type=lambda p: Path(p).resolve(), help="patched experimental worker")
    parser.add_argument("mount", type=lambda p: Path(p).resolve())
    parser.add_argument("local", type=lambda p: Path(p).resolve())
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--size-mib", type=int, default=96)
    parser.add_argument("--trace", action="store_true", help="separate strace run per case and variant")
    args = parser.parse_args()
    library = os.environ["SMARTZIP_7Z_LIBRARY"]
    base = [args.binary, "--backend", f"sevenzip:{library}", "--no-config", "--stateless",
            "--non-interactive", "--no-recursive", "extract"]
    env = os.environ | {"SMARTZIP_ARCHIVE_WORKER": str(args.worker), "LC_ALL": "C"}
    report = {"mount": str(args.mount), "large_mib": args.size_mib, "client_cache": "DONTNEED", "cases": {}}
    with tempfile.TemporaryDirectory(prefix="sz-nfs-in-", dir=args.mount) as s, \
            tempfile.TemporaryDirectory(prefix="sz-nfs-out-", dir=args.local) as d:
        source, local = Path(s), Path(d)
        small = source / "small.zip"
        large = source / "large.zip"
        protected = source / "protected.7z"
        rng = random.Random(42)
        with zipfile.ZipFile(small, "w") as z:
            for i in range(1200):
                z.writestr(f"small-{i:04d}.bin", rng.randbytes(128))
        with zipfile.ZipFile(large, "w") as z, z.open("large.bin", "w") as member:
            for _ in range(args.size_mib):
                member.write(rng.randbytes(1024 * 1024))
        plain = local / "secret.bin"
        plain.write_bytes(rng.randbytes(128 * 1024))
        subprocess.run(["7zz", "a", "-mhe=on", "-mx=0", "-pfixture-password", protected, plain],
                       check=True, stdout=subprocess.DEVNULL)
        passwords = [v for p in [*(f"wrong-{i}" for i in range(6)), "fixture-password"]
                     for v in ("--password", p)]

        def run(name, fixture, members, options, variant, trace=False):
            with fixture.open("rb") as f:
                os.fsync(f.fileno())
                os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            out = local / "out"
            cmd = [*base, fixture, "--embedded", "ignore", "--output", out, "--layout", "raw", "--json", *options]
            prefix = local / (name + "-" + variant)
            if trace:
                cmd = ["strace", "-ff", "-s", "0", "-yy", "-o", prefix,
                       "-e", "trace=read,pread64,lseek,execve", *cmd]
            before = counters(args.mount)
            start = time.monotonic()
            result = subprocess.run(cmd, env=env | {"SMARTZIP_INPUT_BUFFER": variant},
                                    capture_output=True, check=True, timeout=60)
            wall = time.monotonic() - start
            deltas = [y - x for x, y in zip(before, counters(args.mount))]
            data = json.loads(result.stdout)
            assert data["status"] == "completed" and sum(r["written"] for r in data["archive_results"]) == members
            shutil.rmtree(out)
            if trace:
                return reader_trace(prefix, fixture)
            return dict(wall=wall, nfs_client_bytes=deltas[0], nfs_server_bytes=deltas[1], nfs_reads=deltas[2])

        for name, fixture, count, options in (
            ("large-store", large, 1, []), ("small-store", small, 1200, []),
            ("header-password", protected, 1, passwords),
        ):
            rows = {v: [] for v in VARIANTS}
            for i in range(args.samples):
                order = VARIANTS if i % 2 == 0 else VARIANTS[::-1]
                for variant in order:
                    rows[variant].append(run(name, fixture, count, options, variant))
            report["cases"][name] = {
                v: {
                    "median": {k: statistics.median(sample[k] for sample in s) for k in s[0]},
                    "samples": s,
                    **({"worker_trace": run(name, fixture, count, options, v, True)} if args.trace else {}),
                } for v, s in rows.items()
            }

    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
