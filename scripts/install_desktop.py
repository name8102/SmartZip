#!/usr/bin/env python3
"""Build and install the native CLI and desktop application for the current user."""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

from package_native_runtime import copy_runtime

ROOT = Path(__file__).resolve().parents[1]


def load(name, filename):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts' / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def build(profile):
    command = ['cargo', 'build', '--locked', '-p', 'smartzip-cli', '-p', 'smartzip-gui', '-p', 'smartzip-archive',
               '--message-format=json-render-diagnostics']
    if profile == 'release':
        command.append('--release')
    result = subprocess.run(command, cwd=ROOT, stdout=subprocess.PIPE, text=True, check=True)
    binaries = {}
    for line in result.stdout.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        name = message.get('target', {}).get('name')
        if (message.get('reason') == 'compiler-artifact'
                and name in ('smartzip', 'smartzip-gui', 'smartzip-archive-worker') and message.get('executable')):
            binaries[name] = Path(message['executable'])
    if len(binaries) != 3:
        raise RuntimeError('Cargo 未返回 CLI、GUI 和 archive worker 可执行文件')
    if not os.environ.get('SMARTZIP_7Z_LIBRARY'):
        builder = load('package_sevenzip', 'package_sevenzip.py')
        builder.build(binaries['smartzip-gui'].parent / 'lib')
    return binaries


def desktop_exec(path):
    # Desktop Entry Exec uses its own quoting rules, not shell quoting.
    value = str(path).replace('%', '%%')
    for character in ('\\', '"', '`', '$'):
        value = value.replace(character, '\\' + character)
    return '"' + value.replace('\\', '\\\\') + '" -- %F'


def install_linux(binaries, destination):
    installer = load('install_linux', 'install_linux.py')
    bundle = binaries['smartzip-gui'].parent / 'bundle/SmartZip'
    # Build a fresh package, then use the existing installer for staged updates.
    with tempfile.TemporaryDirectory(prefix='smartzip-package-') as temporary:
        source = Path(temporary)
        (source / 'bin').mkdir()
        (source / 'licenses').mkdir()
        shutil.copy2(ROOT / 'resources/icons/SmartZip.png', source / 'SmartZip.png')
        shutil.copy2(ROOT / 'resources/fonts/OFL.txt', source / 'licenses/NotoSansCJK-OFL.txt')
        for name, binary in binaries.items():
            shutil.copy2(binary, source / 'bin' / name)
        copy_runtime(binaries['smartzip-gui'], source / 'bin', binaries['smartzip-archive-worker'])
        version = subprocess.check_output([str(binaries['smartzip']), '--version'], text=True).strip()
        (source / 'release.json').write_text(json.dumps({
            'version': version.removeprefix('smartzip '), 'platform': sys.platform,
            'bundled_backend': True, 'sevenzip_version': json.loads((source / 'bin/lib/licenses/7zip/source.json').read_text())['version'],
        }, indent=2) + '\n')
        installer.install(source, bundle)
    installer.install(bundle, destination)
    data_home = Path(os.environ.get('XDG_DATA_HOME') or Path.home() / '.local/share')
    launcher = data_home / 'applications/org.smartzip.SmartZip.desktop'
    launcher.parent.mkdir(parents=True, exist_ok=True)
    mime = ';'.join(item['mime'] for item in json.loads((ROOT / 'resources/file-types.json').read_text()))
    launcher.write_text('[Desktop Entry]\nType=Application\nName=SmartZip\n'
                        'Comment=Extract and browse archives\n'
                        f'Exec={desktop_exec(destination / "bin/smartzip-gui")}\n'
                        f'Icon={destination / "SmartZip.png"}\n'
                        f'MimeType={mime};\nTerminal=false\nCategories=Utility;Archiving;\n')
    return bundle


def cli_link(destination):
    relative = 'Contents/MacOS/smartzip' if sys.platform == 'darwin' else 'bin/smartzip'
    executable = destination / relative
    cargo_home = Path(os.environ.get('CARGO_HOME', Path.home() / '.cargo')).expanduser()
    link = cargo_home / 'bin/smartzip'
    if link.is_symlink() and link.readlink() == executable:
        return link, executable
    if link.is_symlink() or link.exists():
        raise ValueError(f'保留现有 CLI：{link}。请先移走该文件，或使用 --gui-only。')
    return link, executable


def install_cli(destination):
    # The CLI must use the very same archive worker and dylibs as the GUI.
    link, executable = cli_link(destination)
    if not executable.is_file():
        raise ValueError(f'安装包缺少 CLI：{executable}')
    if not link.is_symlink():
        link.parent.mkdir(parents=True, exist_ok=True)
        link.symlink_to(executable)
    print(f'CLI：{link} → {executable}')


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--profile', choices=['debug', 'release'], default='release')
    parser.add_argument('--destination', default='', help='GUI installation directory')
    parser.add_argument('--gui-only', action='store_true')
    args = parser.parse_args(argv)
    if sys.platform not in ('linux', 'darwin'):
        parser.error('当前支持 Linux 和 macOS 原生安装')
    default = '~/.local/opt/SmartZip' if sys.platform == 'linux' else '~/Applications/SmartZip.app'
    destination = Path(args.destination or default).expanduser().absolute()
    if not args.gui_only:
        cli_link(destination)
    binaries = build(args.profile)
    if sys.platform == 'darwin':
        installer = load('install_macos', 'install-macos.py')
        bundle = installer.PACKAGER.package(binaries['smartzip-gui'],
                                           binaries['smartzip-gui'].parent / 'bundle/SmartZip.app',
                                           worker=binaries['smartzip-archive-worker'], cli=binaries['smartzip'])
        installer.install_bundle(bundle, destination)
    else:
        bundle = install_linux(binaries, destination)
    if not args.gui_only:
        install_cli(destination)
    print(f'GUI 安装位置：{destination}\nGUI 打包产物：{bundle}')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        print(f'安装失败：{error}', file=sys.stderr)
        sys.exit(1)
