#!/usr/bin/env python3
"""Measure first client access to fresh NFS trees. Only the private fixture is created on the server."""
import argparse
import json
import os
import re
import shlex
import subprocess
import tempfile
import time
import zipfile
from pathlib import Path

ap = argparse.ArgumentParser(description=__doc__)
ap.add_argument("mount", type=Path)
ap.add_argument("server")
ap.add_argument("server_mount", type=Path)
ap.add_argument("--count", type=int, default=1000)
ap.add_argument("--binaries", type=lambda p: Path(p).resolve(), nargs=2, metavar=("BASE", "NEW"))
args = ap.parse_args()


def counters():
    text = Path("/proc/self/mountstats").read_text()
    mount = text.split(f" mounted on {args.mount} with fstype nfs")[1].split("\ndevice ")[0]
    return {op: list(map(int, vals.split())) for op, vals in re.findall(
        r"^\s*([A-Z0-9_]+):[ \t]+(\d+(?:[ \t]+\d+){7,})", mount, re.M)}


with tempfile.TemporaryDirectory(dir=args.mount, prefix="sz-inventory-") as tmp, tempfile.TemporaryDirectory() as src:
    folder = Path(tmp)
    archive = Path(src) / "existing.zip"
    cases = ("point", "batch", "interleaved")
    if args.binaries:
        cases = ("baseline", "updated")
        with zipfile.ZipFile(archive, "w") as zip_out:
            for i in range(args.count):
                zip_out.writestr(str(i), b"")
    make = """import sys,pathlib
root=pathlib.Path(sys.argv[1])
for case in sys.argv[3:]:
 for r in range(3):
    p=root/(case+str(r))
    if case in ('baseline','updated'): p=p/'existing'
    p.mkdir(parents=True)
    for i in range(int(sys.argv[2])): (p/str(i)).touch()
"""
    subprocess.run(["ssh", args.server, shlex.join(
        ["python3", "-c", make, str(args.server_mount / folder.name), str(args.count), *cases])], check=True)
    rows = []
    for r in range(3):
        for case in cases if r % 2 == 0 else reversed(cases):
            path = folder / (case + str(r))
            before = counters()
            start = time.monotonic()
            if args.binaries:
                binary = args.binaries[cases.index(case)]
                result = subprocess.run([binary, "--no-config", "--stateless", "--no-recursive", "extract",
                    archive, "--layout", "raw", "--output", path, "--json"], check=True, capture_output=True,
                    env=dict(os.environ, SMARTZIP_ARCHIVE_WORKER=str(binary.with_name("smartzip-archive-worker"))))
                report, = json.loads(result.stdout)["archive_results"]
                assert report["incremental"] == args.count and report["written"] == 0
            else:
                if case != "point":
                    with os.scandir(path) as entries:
                        for entry in entries:
                            if case == "interleaved":
                                entry.stat(follow_symlinks=False)
                for i in range(args.count):
                    assert (path / str(i)).lstat().st_size == 0
            elapsed = time.monotonic() - start
            after = counters()
            rows.append(dict(case=case, wall=elapsed, rpc={
                k: [after[k][i] - v[i] for i in (0, 6, 7)] for k, v in before.items() if after[k][0] != v[0]}))
    print(json.dumps(rows, indent=2))
