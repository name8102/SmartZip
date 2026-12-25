#!/usr/bin/env python3
"""Build, package and install SmartZip for the current macOS user."""
import argparse
import importlib.util
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile

SPEC = importlib.util.spec_from_file_location("package_macos", Path(__file__).with_name("package-macos.py"))
PACKAGER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(PACKAGER)


def validate_destination(destination):
    if destination.suffix != ".app" or destination.is_symlink():
        raise ValueError("安装目标必须是非符号链接的 .app 路径")
    if destination.exists():
        try:
            if (destination / "Contents").is_symlink() or (destination / "Contents/Info.plist").is_symlink():
                raise ValueError("拒绝替换链接到其他目录的应用包")
            with (destination / "Contents/Info.plist").open("rb") as file:
                info = plistlib.load(file)
        except (OSError, plistlib.InvalidFileException) as error:
            raise ValueError(f"拒绝覆盖未知目录：{destination}") from error
        if not isinstance(info, dict) or info.get("CFBundleIdentifier") != PACKAGER.BUNDLE_ID:
            raise ValueError(f"拒绝覆盖其他应用：{destination}")


def verify_bundle(bundle):
    from package_native_runtime import check_materials

    contents = bundle / "Contents"
    validate_destination(bundle)
    if any(path.is_symlink() for path in contents.rglob("*")):
        raise ValueError("应用包包含外部链接")
    for name in ("smartzip", "smartzip-gui", "smartzip-archive-worker", "lib/7z.dylib"):
        if not (contents / "MacOS" / name).is_file():
            raise ValueError(f"应用包缺少：{name}")
    check_materials(contents / "Resources")
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", str(bundle)], check=True)


def install_bundle(source, destination, verify=True):
    source, destination = Path(source), Path(destination)
    validate_destination(destination)
    validate_destination(source)
    if source.resolve() == destination.resolve():
        if verify:
            verify_bundle(source)
        return destination
    if source.resolve().is_relative_to(destination.resolve()) or destination.resolve().is_relative_to(source.resolve()):
        raise ValueError("应用包与安装目标不得相互嵌套")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".smartzip-install-", dir=destination.parent) as temporary:
        staging = Path(temporary) / "SmartZip.app"
        shutil.copytree(source, staging, symlinks=True)
        if verify:
            verify_bundle(staging)
        # Keep the old application until the staged replacement is ready.
        backup = Path(temporary) / "previous.app"
        if destination.exists():
            destination.rename(backup)
        try:
            staging.rename(destination)
        except BaseException:
            if backup.exists():
                backup.rename(destination)
            raise
    return destination


def build(profile):
    spec = importlib.util.spec_from_file_location('install_desktop', Path(__file__).with_name('install_desktop.py'))
    installer = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(installer)
    return installer.build(profile)['smartzip-gui']


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, help="Install an existing signed .app without building")
    parser.add_argument("--profile", choices=["debug", "release"], default="release")
    parser.add_argument("--destination", type=Path, default=Path.home() / "Applications/SmartZip.app")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("此安装脚本仅适用于 macOS")
    destination = args.destination.expanduser().absolute()
    validate_destination(destination)
    source = args.source
    if source is None and Path(__file__).with_name("SmartZip.app").is_dir():
        source = Path(__file__).with_name("SmartZip.app")
    if source is not None:
        print(install_bundle(source.expanduser().absolute(), destination))
        return
    executable = build(args.profile)
    bundle = PACKAGER.package(executable, executable.parent / "bundle/SmartZip.app")
    install_bundle(bundle, destination)
    print(f"已安装：{destination}")
    print("启动该应用，在「系统集成」中配置默认打开方式和 Finder 右键菜单。")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f"安装失败：{error}", file=sys.stderr)
        sys.exit(1)
