#!/usr/bin/env python3
"""Verify unpacking and isolated install/update/remove; never launch GUI windows."""
import argparse
import hashlib
import importlib.util
import json
import plistlib
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile

from package_native_runtime import check_materials, smoke_runtime


def load(path):
    spec = importlib.util.spec_from_file_location('installer', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('archive', type=Path)
    args = parser.parse_args()
    archive = args.archive.resolve()
    with archive.open('rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    assert archive.with_suffix('.gz.sha256').read_text().split()[0] == digest
    with tempfile.TemporaryDirectory(prefix='smartzip-install-check-') as tmp:
        root = Path(tmp)
        with tarfile.open(archive) as source:
            source.extractall(root/'unpacked', filter='data')
        packages = list((root/'unpacked').iterdir())
        assert len(packages) == 1
        package = packages[0]
        assert package.name == archive.name.removesuffix('.tar.gz')
        info = json.loads((package/'release.json').read_text())
        env = dict(HOME=str(root), PATH='/usr/bin:/bin', TMPDIR=str(root),
                   XDG_CONFIG_HOME=str(root/'config'), XDG_DATA_HOME=str(root/'data'))
        def doctor(binary, materials=None):
            version = check_materials(materials or binary.parent / 'lib')
            assert info['bundled_backend'] and version == info['sevenzip_version']
            assert smoke_runtime(binary.parent, version) == info['version']
            subprocess.run([str(binary), '--no-config', '--db', str(root/'private.db'),
                            'history', 'tasks', '--json'], env=env, check=True, capture_output=True, timeout=30)
            assert (root/'private.db').is_file()
        doctor(package/'bin/smartzip')
        if sys.platform == 'linux':
            installer = load(package/'install-linux.py')
            destination = root/'installed with spaces/SmartZip'
            installer.install(package, destination)
            doctor(destination/'bin/smartzip')
            installer.install(package, destination)
            doctor(destination/'bin/smartzip')
            # Removing binaries must not remove the separate state database.
            installer.uninstall(destination)
            assert not destination.exists() and (root/'private.db').exists()
        elif sys.platform == 'darwin':
            installer = load(package/'install-macos.py')
            destination = root/'installed with spaces/SmartZip.app'
            installer.install_bundle(package/'SmartZip.app', destination)
            installer.install_bundle(package/'SmartZip.app', destination)
            import package_macho
            contents = destination / 'Contents'
            programs, resources = contents / 'MacOS', contents / 'Resources'
            plist = plistlib.loads((contents / 'Info.plist').read_bytes())
            assert plist['CFBundleIdentifier'] == 'org.smartzip.SmartZip'
            assert plist['CFBundleExecutable'] == 'smartzip-gui'
            assert plist['SmartZipVersion'] == info['version']
            assert (resources / plist['CFBundleIconFile']).read_bytes().startswith(b'icns')
            assert plist['CFBundleURLTypes'][0]['CFBundleURLSchemes'] == ['smartzip']
            assert plist['CFBundleDocumentTypes'] and all(
                typ['LSHandlerRank'] == 'Alternate' for typ in plist['CFBundleDocumentTypes'])
            for directory in [programs, package / 'bin']:
                files = [p for p in directory.iterdir() if p.is_file()] + list((directory/'lib').glob('*.dylib'))
                package_macho.verify_links(directory, files)
                for file in files:
                    subprocess.run(['/usr/bin/codesign', '--verify', '--strict', str(file)], check=True)
            doctor(programs / 'smartzip', resources)
            # Deleting only the application is the documented macOS uninstall.
            import shutil
            shutil.rmtree(destination)
            assert (root/'private.db').exists()
        else:
            raise AssertionError('unsupported release host')
    print(json.dumps({'verified': ['checksum', 'unpack', 'CLI version, backend source and worker round-trip', 'isolated install and update', 'uninstall preserves state'], 'native_gui': 'user acceptance required'}, indent=2))


if __name__ == '__main__':
    main()
