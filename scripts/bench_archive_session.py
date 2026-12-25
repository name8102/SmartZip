#!/usr/bin/env python3
"""Synthetic macOS SDK/worker benchmark. See docs/archive-browsing-baseline.md."""
import argparse
import hashlib
import json
import math
import os
import platform
import random
import shutil
import statistics
import subprocess
import tempfile
import zipfile
from pathlib import Path

MIB = 1 << 20
CASES = {
    "zip": ("texts.zip", "preview"),
    "solid": ("texts.7z", "preview"),
    "sliding": ("texts.7z", "sliding"),
    "catalog": ("catalog.zip", "preview"),
    "stored": ("stored.zip", "seek"),
    "deflate": ("deflate.zip", "seek"),
    "cancel": ("deflate.zip", "cancel"),
}


def fixtures(root):
    rng = random.Random(20261225)
    texts = root / "texts"
    texts.mkdir()
    with zipfile.ZipFile(root / "texts.zip", "w", zipfile.ZIP_DEFLATED) as z:
        for i in range(48):
            data = rng.randbytes(128 * 1024).hex().encode()
            name = f"sample-{i:04d}.txt"
            (texts / name).write_bytes(data)
            z.writestr(zipfile.ZipInfo(name), data, zipfile.ZIP_DEFLATED)
    subprocess.run(["7z", "a", "-t7z", "-ms=on", "-mmt=1", "-mx=3", "-mtm=off",
                    str(root / "texts.7z"), "*.txt"], cwd=texts, check=True,
                   stdout=subprocess.DEVNULL)
    with zipfile.ZipFile(root / "catalog.zip", "w", zipfile.ZIP_DEFLATED) as z:
        for i in range(20000):
            z.writestr(zipfile.ZipInfo(f"docs/{i:05d}.txt"), rng.randbytes(128).hex().encode(),
                       zipfile.ZIP_DEFLATED)
    block = rng.randbytes(MIB)
    for name, method in [("stored", zipfile.ZIP_STORED), ("deflate", zipfile.ZIP_DEFLATED)]:
        with zipfile.ZipFile(root / f"{name}.zip", "w", method) as z:
            with z.open("stream.bin", "w") as w:
                for _ in range(64):
                    w.write(block)


def summary(runs):
    def median(*keys):
        values = []
        for run in runs:
            for key in keys:
                run = run[key]
            values.append(run)
        return statistics.median(values)

    result = {"open_us": median("open_us"), "release_us": median("release_us")}
    if "cancel" in runs[0]:
        result["cancel_us"] = median("cancel", "cancel_us")
    else:
        result["first_us"] = median("first_us")
        for step in ["forward", "reverse"]:
            times = sorted(t for run in runs for t in run[step]["us"])
            for p in (50, 95):
                result[f"{step}_p{p}_us"] = times[math.ceil(len(times)*p/100) - 1]
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--target", type=Path,
                        default=Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("at least one sample required")
    driver = (args.target / "examples/bench_session").resolve(strict=True)
    worker = (args.target / "smartzip-archive-worker").resolve(strict=True)
    library = Path(os.environ["SMARTZIP_7Z_LIBRARY"]).resolve(strict=True)
    report = {
        "platform": platform.platform(),
        "cpu": subprocess.check_output(["sysctl", "-n", "machdep.cpu.brand_string"], text=True).strip(),
        "bytes_ram": int(subprocess.check_output(["sysctl", "-n", "hw.memsize"])),
        "runs": {name: [] for name in CASES},
    }
    with tempfile.TemporaryDirectory(prefix="smartzip-browse-") as workspace:
        root = Path(workspace).resolve()
        # Cargo may relink a shared debug worker during a multi-run sample.
        driver = Path(shutil.copy(driver, root))
        worker = Path(shutil.copy(worker, root))
        report["sha256"] = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                            for p in (driver, worker, library)}
        fixtures(root)
        report["archive_bytes"] = {path.name: path.stat().st_size for path in root.glob("*.*")}
        tmp = root / ".browse-tmp"
        tmp.mkdir()
        env = dict(os.environ, SMARTZIP_ARCHIVE_WORKER=str(worker),
                   SMARTZIP_CONFIG=str(root / "config.toml"),
                   SMARTZIP_7Z_LIBRARY=str(library), SMARTZIP_SEVENZIP_LIBRARY=str(library), TMPDIR=str(tmp))
        for n in range(args.samples):
            for case in (reversed(CASES) if n % 2 else CASES):
                path, mode = CASES[case]
                run = json.loads(subprocess.check_output([driver, root / path, mode],
                                                        cwd=root, env=env, timeout=180))
                report["runs"][case].append(run)
                print(n + 1, case, summary([run]), flush=True)
                if any(tmp.iterdir()) or run["released"]["temp_bytes"] or run["released"]["worker_rss"]:
                    raise RuntimeError(f"{case}: idle release left temp data or worker")
    report["summary"] = {k: summary(runs) for k, runs in report["runs"].items()}
    args.output.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report["summary"], indent=2))


if __name__ == "__main__":
    main()
