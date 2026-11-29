#!/usr/bin/env python3
"""Count actual sibling-directory enumeration by all CLI + worker threads."""
import argparse, json, os, random, subprocess, tempfile
from pathlib import Path

ap = argparse.ArgumentParser(description=__doc__)
ap.add_argument("binaries", nargs="+", type=lambda p: Path(p).resolve())
args = ap.parse_args()
with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    source = root / "sources"
    source.mkdir()
    payload = random.Random(17).randbytes(24000)
    (root / "member").write_bytes(payload)
    subprocess.run(["7zz", "a", "-mx=0", "-v10k", source / "split.7z", "member"], cwd=root,
                   stdout=subprocess.DEVNULL, check=True)
    for i in range(2400):
        (source / f"sibling{i}").touch()
    rows = []
    for i, binary in enumerate(args.binaries):
        out = root / str(i)
        trace = root / "trace"
        result = subprocess.run(["strace", "-f", "-y", "-e", "trace=getdents64", "-o", trace, binary,
            "--no-config", "--stateless", "--no-recursive", "extract", source / "split.7z.001",
            "--output", out, "--json"], env=dict(os.environ, SMARTZIP_ARCHIVE_WORKER=str(binary.with_name("smartzip-archive-worker"))),
            check=True, capture_output=True)
        row, = json.loads(result.stdout)["archive_results"]
        assert row["written"] == 1 and next(p for p in out.rglob("member")).read_bytes() == payload
        reads = [s for s in trace.read_text().splitlines() if "getdents64(" in s and f"<{source}>" in s]
        rows.append({"binary": binary.parent.name, "siblings": 2400, "getdents64": len(reads),
                     "reads_to_eof": sum(s.endswith("= 0") for s in reads)})
    print(json.dumps(rows, indent=2))
