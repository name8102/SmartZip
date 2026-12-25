#!/usr/bin/env python3
"""Build a local application bundle; never install or change file associations."""
import argparse
import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile

from package_native_runtime import check_materials, copy_runtime, runtime_files, smoke_runtime

ROOT = Path(__file__).resolve().parents[1]
BUNDLE_ID = "org.smartzip.SmartZip"


def info_plist():
    import tomllib
    version = tomllib.loads((ROOT / "crates/smartzip-gui/Cargo.toml").read_text())["package"]["version"]
    formats = json.loads((ROOT / "resources/file-types.json").read_text())
    return {
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleIconFile": "SmartZip.icns",
        "CFBundleExecutable": "smartzip-gui",
        "CFBundleName": "SmartZip",
        "CFBundleDisplayName": "SmartZip",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version.split("-", 1)[0],
        "SmartZipVersion": version,
        "CFBundleVersion": "1",
        "LSMinimumSystemVersion": "14.0",
        "NSHighResolutionCapable": True,
        "CFBundleURLTypes": [{"CFBundleURLName": BUNDLE_ID, "CFBundleURLSchemes": ["smartzip"], "CFBundleTypeRole": "Viewer"}],
        "CFBundleDocumentTypes": [{
            "CFBundleTypeName": item["label"] + " archive",
            "CFBundleTypeRole": "Viewer", "LSHandlerRank": "Alternate",
            "CFBundleTypeExtensions": [item["extension"]],
            "LSItemContentTypes": [item["uti"]],
        } for item in formats],
        "UTImportedTypeDeclarations": [{
            "UTTypeIdentifier": item["uti"],
            "UTTypeDescription": item["label"] + " archive",
            "UTTypeConformsTo": ["public.archive", "public.data"],
            "UTTypeTagSpecification": {"public.filename-extension": [item["extension"]], "public.mime-type": item["mime"]},
        } for item in formats],
    }


def package(binary, output, sign=True, worker=None, library=None, cli=None):
    binary, output = Path(binary), Path(output)
    if not binary.is_file():
        raise ValueError(f"Build the GUI first: missing {binary}")
    if output.is_symlink():
        raise ValueError("Refusing to replace a symbolic-link bundle")
    if output.exists():
        try:
            if (output / "Contents").is_symlink() or (output / "Contents/Info.plist").is_symlink():
                raise ValueError("Refusing to replace a linked bundle")
            with (output / "Contents/Info.plist").open("rb") as source:
                old = plistlib.load(source)
        except (OSError, plistlib.InvalidFileException) as error:
            raise ValueError("Refusing to replace an unknown bundle") from error
        if not isinstance(old, dict) or old.get("CFBundleIdentifier") != BUNDLE_ID:
            raise ValueError("Refusing to replace a different application's bundle")
    cli = Path(cli or binary.with_name('smartzip'))
    if not cli.is_file():
        raise ValueError(f"Build the CLI first: missing {cli}")
    if sign and sys.platform != 'darwin':
        raise ValueError("A signed bundle must be built on macOS")
    runtime_files(binary, worker, library, platform='darwin')
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".smartzip-package-", dir=output.parent) as temporary:
        staging = Path(temporary) / "SmartZip.app"
        executable = staging / "Contents/MacOS/smartzip-gui"
        executable.parent.mkdir(parents=True)
        shutil.copy2(binary, executable)
        executable.chmod(0o755)
        cli_target = executable.with_name("smartzip")
        shutil.copy2(cli, cli_target)
        cli_target.chmod(0o755)
        # macOS treats files in Contents/MacOS as nested code during signing.
        resources = staging / "Contents/Resources"
        copy_runtime(binary, executable.parent, worker, library, platform='darwin', resources=resources)
        shutil.copy2(ROOT / "resources/icons/SmartZip.icns", resources / "SmartZip.icns")
        licenses = resources / "licenses"
        shutil.copy2(ROOT / "resources/fonts/OFL.txt", licenses / "NotoSansCJK-OFL.txt")
        with (staging / "Contents/Info.plist").open("wb") as target:
            plistlib.dump(info_plist(), target)
        shutil.copy2(ROOT / "LICENSE", licenses / "SmartZip.txt")
        if sign:
            import package_macho
            version = check_materials(resources, ROOT / "nix/sevenzip-source.json")
            package_macho.relocate(executable.parent, [
                executable, cli_target, executable.with_name("smartzip-archive-worker"),
            ], licenses)
            package_macho.sign(staging)
            subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", str(staging)], check=True)
            if smoke_runtime(executable.parent, version) != info_plist()["SmartZipVersion"]:
                raise ValueError("CLI and GUI package versions disagree")
        backup = Path(temporary) / "previous.app"
        if output.exists():
            output.rename(backup)
        try:
            staging.rename(output)
        except BaseException:
            if backup.exists():
                backup.rename(output)
            raise
    return output


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", choices=["debug", "release"], default="release")
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--cli", type=Path)
    parser.add_argument("--worker", type=Path)
    parser.add_argument("--library", type=Path)
    args = parser.parse_args()
    target = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target")
    binary = args.binary or target / args.profile / "smartzip-gui"
    output = args.output or binary.parent / "bundle" / "SmartZip.app"
    print(package(binary, output, worker=args.worker, library=args.library, cli=args.cli))
