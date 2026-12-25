#!/usr/bin/env python3
"""Copy the native archive worker and redistributable 7-Zip materials; never download."""
import os
from pathlib import Path
import shutil
import sys

LICENSE_FILES = ('License.txt', 'copying.txt', 'unRarLicense.txt', 'source.json')
LIBRARY_NAMES = {'linux': '7z.so', 'darwin': '7z.dylib', 'win32': '7z.dll'}


def runtime_files(binary, worker=None, library=None, platform=None):
    platform = platform or sys.platform
    directory = Path(binary).resolve().parent
    worker = Path(worker or os.environ.get('SMARTZIP_ARCHIVE_WORKER')
                  or directory / ('smartzip-archive-worker.exe' if platform == 'win32'
                                  else 'smartzip-archive-worker'))
    library = Path(library or os.environ.get('SMARTZIP_7Z_LIBRARY')
                   or directory / 'lib' / LIBRARY_NAMES[platform])
    licenses = library.parent / 'licenses/7zip'
    source = library.parent / '7zip-source.tar.xz'
    if library.parent.parent.name == 'lib' and library.parent.name == 'smartzip':
        prefix = library.parents[2]
        licenses = prefix / 'share/licenses/7zip'
        source = prefix / 'share/smartzip/7zip-source.tar.xz'
    required = [worker, library, source] + [licenses / name for name in LICENSE_FILES]
    for path in required:
        if not path.is_file():
            raise ValueError(f'Missing native runtime material: {path}; build the archive worker '
                             'and run scripts/package_sevenzip.py --output <binary-directory>/lib')
    return worker, library, licenses, source


def copy_runtime(binary, destination, worker=None, library=None, platform=None, *, resources=None):
    platform = platform or sys.platform
    worker, library, licenses, source = runtime_files(binary, worker, library, platform)
    destination = Path(destination)
    destination.mkdir(parents=True, exist_ok=True)
    worker_name = 'smartzip-archive-worker.exe' if platform == 'win32' else 'smartzip-archive-worker'
    shutil.copy2(worker, destination / worker_name)
    (destination / worker_name).chmod(0o755)
    libraries = destination / 'lib'
    libraries.mkdir(exist_ok=True)
    shutil.copy2(library, libraries / LIBRARY_NAMES[platform])
    resources = Path(resources) if resources is not None else libraries
    resources.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, resources / '7zip-source.tar.xz')
    # Do not inherit the Nix store's 0555 directory mode: upgrades and
    # uninstallation must be able to remove all files as the current user.
    copied = resources / 'licenses/7zip'
    copied.mkdir(parents=True, exist_ok=True)
    for name in LICENSE_FILES:
        shutil.copyfile(licenses / name, copied / name)
    return worker, library


def check_materials(resources, pin=None):
    """Check the actual source archive, not just its advertised filename."""
    import hashlib
    import json

    resources = Path(resources)
    metadata = json.loads((resources / 'licenses/7zip/source.json').read_text())
    if pin is not None and metadata != json.loads(pin.read_text()):
        raise ValueError('Unexpected 7-Zip build metadata')
    with (resources / '7zip-source.tar.xz').open('rb') as stream:
        digest = hashlib.sha256()
        for block in iter(lambda: stream.read(128 * 1024), b''):
            digest.update(block)
        if digest.hexdigest() != metadata.get('sha256'):
            raise ValueError('7-Zip source SHA-256 mismatch')
    for name in LICENSE_FILES:
        if not (resources / 'licenses/7zip' / name).stat().st_size:
            raise ValueError(f'Empty 7-Zip license: {name}')
    return metadata['version']


def smoke_runtime(directory, version):
    """Verify the staged worker, library and CLI without the dev shell or host state."""
    import json
    import subprocess
    import tempfile

    directory = Path(directory).resolve()
    binary = directory / 'smartzip'
    library = directory / 'lib' / LIBRARY_NAMES[sys.platform]
    with tempfile.TemporaryDirectory(prefix='smartzip-runtime-') as work:
        home = Path(work).resolve()
        env = {'HOME': str(home), 'PATH': '/usr/bin:/bin', 'TMPDIR': str(home),
               'XDG_CONFIG_HOME': str(home / 'config'), 'XDG_DATA_HOME': str(home / 'data')}
        def run(*args, data=b''):
            return subprocess.run([str(binary), '--no-config', '--stateless', *args], cwd=home,
                                  env=env, input=data, stdout=subprocess.PIPE, check=True, timeout=30).stdout
        doctor = json.loads(run('doctor', '--json'))
        if not any(b['family'] == '7z' and b['version'] == version
                   and b['library'] and Path(b['library']).resolve() == library.resolve()
                   for b in doctor['backends']):
            raise ValueError('Staged 7-Zip library or version differs from the packaged materials')
        payload = b'SmartZip packaged worker\0\xff'
        archive = run('a', '-', '--stdin-name', 'probe.bin', '-f', 'zip', '-o', '-', data=payload)
        if run('p', '-', '--name', 'probe.bin', data=archive) != payload:
            raise ValueError('Packaged archive round-trip failed')
        return doctor['version']
