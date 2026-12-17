#!/usr/bin/env python3
"""Paired warm-cache comparisons using release binaries with sibling workers (macOS)."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import random
import re
import shutil
import statistics
import subprocess
import tempfile
import time
import zipfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("baseline", type=Path)
parser.add_argument("updated", type=Path)
parser.add_argument("--samples", type=int, default=5)
parser.add_argument("--output", type=Path, required=True)
args = parser.parse_args()
variants = {
    name: (binary.resolve(), {
        "SMARTZIP_ARCHIVE_WORKER": str(binary.resolve().with_name("smartzip-archive-worker")),
    })
    for name, binary in (("baseline", args.baseline), ("updated", args.updated))
}
rng = random.Random(840)
results = {"host": platform.platform(), "scope": "APFS, warm cache, release, native 7-Zip, fresh destinations",
           "binaries": {
               name: {
                   "cli_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                   "worker_sha256": hashlib.sha256(
                       Path(env["SMARTZIP_ARCHIVE_WORKER"]).read_bytes()
                   ).hexdigest(),
               }
               for name, (binary, env) in variants.items()
           }, "cases": {}}
with tempfile.TemporaryDirectory(prefix="smartzip-bench-") as work:
    root = Path(work)
    small = root / "members.zip"
    with zipfile.ZipFile(small, "w", zipfile.ZIP_DEFLATED) as archive:
        for i in range(3000):
            name = "".join(chr(97 + (i // 26**j) % 26) for j in range(3))
            archive.writestr(f"{name}.txt", b"x" * 128)
    many = []
    for i in range(32):
        path = root / f"archive{i}.zip"
        with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as archive:
            archive.writestr("file.txt", b"x" * 128)
        many.append(path)
    large = root / "stored.zip"
    with zipfile.ZipFile(large, "w", zipfile.ZIP_STORED) as archive, archive.open("payload.dat", "w") as data:
        for _ in range(256):
            data.write(rng.randbytes(1024 * 1024))
    encrypted = root / "password.zip"
    source = root / "secret.txt"
    source.write_text("password benchmark payload")
    subprocess.run([shutil.which("7zz") or shutil.which("7z"), "a", "-tzip", "-mem=AES256",
                    "-pbenchmark", encrypted, source.name], cwd=root, check=True, capture_output=True)
    solid = root / "solid.7z"
    solid_sources = root / "solid-files"
    solid_sources.mkdir()
    for i in range(64):
        (solid_sources / f"{i:02}.bin").write_bytes(bytes([i]) * (64 * 1024))
    subprocess.run([shutil.which("7zz") or shutil.which("7z"), "a", "-ms=on", solid, "."],
                   cwd=solid_sources, check=True, capture_output=True)
    cases = {
        "3000 deflated members, recursive": ([small], [], 3000),
        "32 small independent archives": (many, ["--no-recursive"], 32),
        "256 MiB stored member": ([large], ["--no-recursive"], 1),
        "64 solid 7z members, 4 MiB": ([solid], ["--no-recursive"], 64),
        "16 wrong AES passwords, then valid": ([encrypted], ["--no-recursive"], 1),
        "incremental 3000 members": ([small], ["--no-recursive", "--set", 'extraction.output.on_conflict="rename"'], 3000),
    }
    for name, (inputs, options, count) in cases.items():
        case_variants = variants
        rows = {variant: [] for variant in case_variants}
        for sample in range(args.samples):
            for variant in (case_variants if sample % 2 == 0 else reversed(case_variants)):
                binary, env = variants[variant]
                output = root / "out"
                db = root / "state.db"
                global_opts = ["--no-config", "--db", db] if name.startswith("incremental") else ["--no-config", "--stateless"]
                command = [binary, *global_opts, *options, "extract", *inputs, "--layout", "raw", "--output", output, "--json"]
                if name.startswith("16 wrong"):
                    for password in [f"bad-{i}" for i in range(16)] + ["benchmark"]:
                        command.extend(["--password", password])
                if name.startswith("incremental"):
                    command.append("--force")
                    subprocess.run(command, env=os.environ | env, capture_output=True, check=True)
                started = time.perf_counter()
                run = subprocess.run(["/usr/bin/time", "-lp", *command],
                                     env=os.environ | env, text=True, capture_output=True, check=True, timeout=90)
                delta = time.perf_counter() - started
                data = json.loads(run.stdout)
                assert data["status"] == "completed", data
                actual = sum(1 for p in output.rglob("*") if p.is_file())
                assert actual in {count, 2 * count}, (name, variant, actual)
                hit = re.search(r"(\d+)\s+maximum resident set size", run.stderr)
                def match(metric):
                    m = re.search(metric, run.stderr, re.MULTILINE)
                    return float(m[1]) if m else None
                rows[variant].append({"wall_s": delta, "user_s": match(r"^user ([0-9.]+)"),
                                      "sys_s": match(r"^sys ([0-9.]+)"),
                                      "max_rss_bytes": int(hit[1]) if hit else None,
                                      "block_inputs": match(r"^(\s*\d+)\s+block input operations"),
                                      "block_outputs": match(r"^(\s*\d+)\s+block output operations"),
                                      "files": actual})
                shutil.rmtree(output)
                for state in root.glob("state.db*"):
                    state.unlink()
        launches = {}
        # The extra run counts starts separately so the wrapper does not affect timing.
        wrapper = root / "worker"
        wrapper.write_text('#!/bin/sh\nprintf "worker\\n" >> "$BENCH_COUNT"\nexec "$BENCH_WORKER" "$@"\n')
        wrapper.chmod(0o700)
        for variant, (binary, env) in variants.items():
            count_file = root / "worker-count"
            count_file.write_text("")
            output = root / "counted"
            command = [binary, "--no-config", "--stateless", *options,
                       "extract", *inputs, "--layout", "raw", "--output", output, "--json"]
            if name.startswith("16 wrong"):
                for password in [f"bad-{i}" for i in range(16)] + ["benchmark"]:
                    command.extend(["--password", password])
            if name.startswith("incremental"):
                subprocess.run(command, env=os.environ | env, capture_output=True, check=True)
            subprocess.run(command, env=os.environ | env | {
                "SMARTZIP_ARCHIVE_WORKER": str(wrapper), "BENCH_COUNT": str(count_file),
                "BENCH_WORKER": str(binary.parent / "smartzip-archive-worker"),
            }, capture_output=True, check=True, timeout=90)
            launches[variant] = count_file.read_text().count("\n")
            shutil.rmtree(output)
        results["cases"][name] = {
            variant: {"samples": samples, "worker_starts": launches[variant],
                      "median_s": statistics.median(row["wall_s"] for row in samples)}
            for variant, samples in rows.items()
        }
        print(name, {v: round(x["median_s"], 4) for v, x in results["cases"][name].items()}, flush=True)
args.output.write_text(json.dumps(results, ensure_ascii=False, indent=2) + "\n")
