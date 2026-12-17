#!/usr/bin/env python3
"""Compare real archive input on APFS; collect application-level I/O separately."""
import argparse
import json
import os
from pathlib import Path
import random
import shutil
import statistics
import struct
import subprocess
import tempfile
import time
import zipfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=lambda p: Path(p).resolve())
    parser.add_argument("updated", type=lambda p: Path(p).resolve())
    parser.add_argument("--source", type=Path, default=Path(tempfile.gettempdir()))
    parser.add_argument("--samples", type=int, default=9)
    parser.add_argument("--size-mib", type=int, default=128)
    args = parser.parse_args()
    library = Path(os.environ["SMARTZIP_7Z_LIBRARY"]).resolve()
    tools = {"baseline": args.baseline, "updated": args.updated}
    totals_fields = ("opens", "reads", "bytes", "seeks", "stats", "lstats", "fstats")
    with tempfile.TemporaryDirectory(dir=args.source, prefix="smartzip-apfs-input-") as tmp:
        root = Path(tmp).resolve()
        source = root / "archives"
        source.mkdir()
        counters = root / "apfs-source-count.dylib"
        count_source = Path(__file__).with_name("apfs-source-count.c")
        subprocess.run(
            ["clang", "-O2", "-Wall", "-Wextra", "-dynamiclib", count_source, "-o", counters],
            check=True,
        )
        zip_path = source / "stored.zip"
        block = random.Random(42).randbytes(1024 * 1024)
        with zipfile.ZipFile(zip_path, "w") as zf, zf.open("payload.bin", "w") as entry:
            for _ in range(args.size_mib):
                entry.write(block)

        carrier = source / "carrier.bin"
        with carrier.open("wb") as out, zip_path.open("rb") as inp:
            out.write(bytes(8 * 1024 * 1024))
            shutil.copyfileobj(inp, out)
        commented = source / "commented.zip"
        shutil.copyfile(zip_path, commented)
        with zipfile.ZipFile(commented, "a") as zf:
            zf.comment = b"valid ZIP comment"

        crowded = source / "crowded"
        crowded.mkdir()
        for i in range(4000):
            (crowded / f"unrelated-{i:04}.dat").touch()
        seed_data = root / "split-payload.bin"
        seed_data.write_bytes(block[:170 * 1024])
        subprocess.run(
            ["7zz", "a", "-t7z", "-mx=0", "-v64k", crowded / "split.7z", seed_data],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        cases = {
            "stored-detect": ("detect", zip_path),
            "stored-list": ("list", zip_path),
            "carrier-detect": ("detect", carrier),
            "commented-detect": ("detect", commented),
            "split-list": ("list", crowded / "split.7z.001"),
        }

        def run(case, exe, counts=None):
            argv = [
                str(exe), "--backend", f"sevenzip:{library}", case[0], "--no-config", "--non-interactive", "--stateless",
                "--json", str(case[1]),
            ]
            env = os.environ | {
                "SMARTZIP_7Z_LIBRARY": str(library),
                "SMARTZIP_ARCHIVE_WORKER": str(exe.with_name("smartzip-archive-worker")),
            }
            if counts is not None:
                counts.mkdir()
                env.update(
                    DYLD_INSERT_LIBRARIES=str(counters),
                    SMARTZIP_BENCH_SOURCE=str(source),
                    SMARTZIP_BENCH_COUNTS=str(counts),
                )
            before = time.perf_counter()
            result = subprocess.run(argv, env=env, capture_output=True, check=True)
            elapsed = time.perf_counter() - before
            report = json.loads(result.stdout)
            if case[0] == "detect":
                findings = report["embedded_findings"]
                assert report["detected_format"] == "Zip" and len(findings) == 1, report
                assert findings[0]["size"] == case[1].stat().st_size - findings[0]["offset"]
                if case[1] == carrier:
                    assert findings[0]["offset"] == 8 * 1024 * 1024
            else:
                name = "split-payload.bin" if case[1].parent == crowded else "payload.bin"
                assert any(entry.get("path") == name for entry in report["entries"]), report
            return elapsed

        result = {}
        for name, case in cases.items():
            row = {"baseline": [], "updated": []}
            for label, exe in tools.items():
                run(case, exe)
            for sample in range(args.samples):
                for label in (("baseline", "updated") if sample % 2 == 0
                              else ("updated", "baseline")):
                    row[label].append(run(case, tools[label]))
            counts = {}
            for label, exe in tools.items():
                count_dir = root / f"counts-{name}-{label}"
                run(case, exe, count_dir)
                aggregates = {}
                for record in sorted(count_dir.iterdir()):
                    process = record.name.rsplit(".", 1)[0]
                    values = struct.unpack("=7Q", record.read_bytes())
                    total = aggregates.setdefault(process, dict.fromkeys(totals_fields, 0))
                    for field, value in zip(totals_fields, values):
                        total[field] += value
                assert "smartzip" in aggregates and "smartzip-archive-worker" in aggregates, (name, label, aggregates)
                counts[label] = aggregates
            result[name] = {
                "wall_seconds": row,
                "median_seconds": {label: statistics.median(times) for label, times in row.items()},
                "application_io": counts,
            }
        print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
