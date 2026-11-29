#!/usr/bin/env python3
"""End-to-end verification of staged small-member publication on Linux NFS."""
import argparse
import calendar
import hashlib
import json
import os
from pathlib import Path
import random
import re
import stat
import struct
import subprocess
import tempfile
import zipfile


def archive(path, payloads, corrupt=()):
    entries = {}
    with zipfile.ZipFile(path, "w") as z:
        for i, (name, data) in enumerate(payloads.items()):
            timestamp = (2019, 1, 2, 3, 4, (i * 2) % 60)
            mode = (0o654, 0o701, 0o644, 0o660)[i % 4]
            info = zipfile.ZipInfo(name, timestamp)
            info.create_system = 3
            info.external_attr = (stat.S_IFREG | mode) << 16
            z.writestr(info, data)
            entries[name] = (data, mode, calendar.timegm(timestamp) * 10**9)
    with zipfile.ZipFile(path) as z, path.open("r+b") as raw:
        for name in corrupt:
            raw.seek(z.getinfo(name).header_offset)
            header = raw.read(30)
            assert header[:4] == b"PK\x03\x04"
            raw.seek(sum(struct.unpack_from("<HH", header, 26)), 1)
            original = raw.read(1)
            raw.seek(-1, 1)
            raw.write(bytes([original[0] ^ 0x80]))
    return entries


def verify_tree(base, stem, wanted):
    prefix = base / stem
    assert {p.relative_to(base) for p in base.rglob("*")} == {
        Path(stem), *(Path(stem) / name for name in wanted)
    }, list(base.rglob("*"))
    for name, (payload, mode, mtime_ns) in wanted.items():
        path = prefix / name
        metadata = path.lstat()
        assert stat.S_ISREG(metadata.st_mode), path
        assert path.read_bytes() == payload, path
        assert stat.S_IMODE(metadata.st_mode) == mode, (path, oct(metadata.st_mode), oct(mode))
        assert metadata.st_mtime_ns == mtime_ns, (path, metadata.st_mtime_ns, mtime_ns)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda p: Path(p).resolve())
    parser.add_argument("nfs", type=lambda p: Path(p).resolve())
    args = parser.parse_args()
    library = Path(os.environ["SMARTZIP_7Z_LIBRARY"]).resolve()
    worker = args.binary.with_name("smartzip-archive-worker")
    env = os.environ | {
        "TZ": "UTC", "LC_ALL": "C", "SMARTZIP_ARCHIVE_WORKER": str(worker),
        "SMARTZIP_7Z_LIBRARY": str(library),
    }
    sentinel = (b"original target must survive", 0o600, 10**18)
    samples = {}

    with tempfile.TemporaryDirectory(prefix="smartzip-nfs-publish-", dir=args.nfs) as dst, \
            tempfile.TemporaryDirectory(prefix="smartzip-nfs-trace-") as src:
        destination, source = Path(dst), Path(src)
        mount = subprocess.check_output(
            ["findmnt", "-n", "-t", "nfs,nfs4", "-T", dst, "-o", "SOURCE,FSTYPE,OPTIONS"], text=True
        ).strip()
        assert mount.split()[1] in ("nfs", "nfs4"), mount

        def run(label, path, policy, existing=(), inject=False, expected_exit=0, passwords=()):
            base = destination / label
            output = base / path.stem
            output.mkdir(parents=True)
            for name in existing:
                target = output / name
                payload, mode, mtime_ns = sentinel
                target.write_bytes(payload)
                target.chmod(mode)
                os.utime(target, ns=(mtime_ns, mtime_ns))
            cmd = [
                args.binary, "--backend", f"sevenzip:{library}", "--no-config", "--stateless",
                "--set", 'extraction.output.incremental="off"',
                "--non-interactive", "--no-recursive", "--on-conflict", policy, "extract", path,
                "--layout", "raw", "--output", base, "--manifest", "--json",
            ]
            for password in passwords:
                cmd.extend(["--password", password])
            trace = source / label
            if inject:
                cmd = [
                    "strace", "-ff", "-yy", "-s", "256", "-o", trace,
                    "-e", "trace=fdatasync,link,linkat,rename,renameat,renameat2",
                    "-e", "inject=fdatasync:error=EIO:when=1", *cmd,
                ]
            result = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=45)
            assert result.returncode == expected_exit, (
                label, result.returncode, result.stderr, result.stdout[:2000]
            )
            report = json.loads(result.stdout)
            assert report["status"] == ("completed" if expected_exit == 0 else "partial"), report
            decisions = [
                e["kind"]["Decision"] for e in report["events"]
                if isinstance(e["kind"], dict) and "Decision" in e["kind"]
                and e["kind"]["Decision"]["stage"] == "storage_output"
            ]
            assert len(decisions) == 1 and decisions[0]["action"] == "parallel_verified_write", (
                label, decisions
            )
            row, = report["archive_results"]
            assert Path(row["output"]) == output, row
            failures = {f["path"]: f for f in row["member_failures"]}
            published = {m["original"] for m in row["manifest"] if m["status"] == "written"}
            assert len(published) == row["written"] and published.isdisjoint(failures), row
            samples[label] = {
                "status": report["status"], "exit": result.returncode, "written": row["written"],
                "writer_decision": decisions[0]["reason"],
                "failures": {n: f["category"] for n, f in failures.items()},
            }

            if inject:
                traces = "\n".join(p.read_text() for p in sorted(source.glob(f"{label}.*")))
                faults = re.findall(r"^fdatasync\(\d+<([^>]+)>\).*EIO.*\(INJECTED\)", traces, re.M)
                assert faults and len(faults) == len(failures), (label, faults, failures)
                assert all(Path(p).is_relative_to(base) and not os.path.lexists(p) for p in faults)
                for name, failure in failures.items():
                    assert failure["category"] == "io" and "os error 5" in failure["reason"], failure
                    assert f'"{output / name}"' not in traces, (label, name)
                samples[label]["injected_fdatasync"] = len(faults)
                samples[label]["successful_fdatasync"] = len(
                    re.findall(r"^fdatasync\(.*= 0$", traces, re.M)
                )
                samples[label]["failed_final_publication_syscalls"] = 0
            return base, failures

        mixed = source / "mixed.zip"
        rng = random.Random(124)
        entries = archive(mixed, {
            "small.bin": b"v", "at-limit.bin": rng.randbytes(65536),
            "empty.bin": b"", "large.bin": rng.randbytes(65537),
        })
        for label, policy, existing in (
            ("mixed", "overwrite", ()), ("rename", "rename", ("small.bin",)),
            ("overwrite", "overwrite", ("small.bin",)),
        ):
            base, failures = run(label, mixed, policy, existing)
            assert not failures
            wanted = dict(entries)
            if policy == "rename":
                wanted["small (2).bin"] = wanted["small.bin"]
                wanted["small.bin"] = sentinel
            verify_tree(base, mixed.stem, wanted)

        damaged = source / "damaged.zip"
        entries = archive(damaged, {
            "bad.bin": b"wrong data", "good.bin": b"valid member", "good2.bin": b"other valid",
        }, ("bad.bin",))
        base, failures = run("crc", damaged, "overwrite", expected_exit=2)
        assert set(failures) == {"bad.bin"}, failures
        assert failures["bad.bin"]["category"] == "checksum_mismatch", failures
        assert failures["bad.bin"].get("native_code") == 3, failures
        entries.pop("bad.bin")
        verify_tree(base, damaged.stem, entries)

        encrypted = source / "encrypted.zip"
        entries = archive(encrypted, {"public-a.bin": b"hello", "public-b.bin": b"world"})
        (source / "secret.bin").write_bytes(b"secret member")
        subprocess.run(["7zz", "a", "-pfixture-only", "-mem=AES256", str(encrypted), "secret.bin"],
                       cwd=source, stdout=subprocess.DEVNULL, check=True)
        base, failures = run("password", encrypted, "overwrite", expected_exit=2, passwords=("invalid-fixture",))
        assert set(failures) == {"secret.bin"}, failures
        verify_tree(base, encrypted.stem, entries)

        fault = source / "fault.zip"
        small = {f"small-{i:02}.bin": rng.randbytes(i + 17) for i in range(12)}
        entries = archive(fault, small | {"large.bin": rng.randbytes(65537)})
        for label, replacing in (("sync-new", False), ("sync-overwrite", True)):
            base, failures = run(
                label, fault, "overwrite", entries if replacing else (), inject=True, expected_exit=2
            )
            assert "large.bin" in failures and 1 < len(failures) < len(entries), failures
            wanted = {n: data for n, data in entries.items() if n not in failures}
            if replacing:
                wanted.update(dict.fromkeys(failures, sentinel))
            verify_tree(base, fault.stem, wanted)

    print(json.dumps({
        "platform": f"{os.uname().sysname} {os.uname().release} {os.uname().machine}",
        "mount": mount,
        "smartzip_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
        "worker_sha256": hashlib.sha256(worker.read_bytes()).hexdigest(), "cases": samples,
    }, indent=2))


if __name__ == "__main__":
    main()
