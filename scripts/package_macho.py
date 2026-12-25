"""Relocate the actual Darwin binaries in staging; never mutate the build tree."""
import os
import platform
from pathlib import Path
import shutil
import subprocess

SYSTEM = ('/usr/lib/', '/System/Library/')
LOAD = {'LC_LOAD_DYLIB', 'LC_REEXPORT_DYLIB', 'LC_LOAD_WEAK_DYLIB', 'LC_LOAD_UPWARD_DYLIB'}


def load_commands(binary):
    # Unlike otool -L, this distinguishes the dylib's own ID from a dependency.
    data = subprocess.check_output(['/usr/bin/otool', '-l', str(binary)], text=True)
    command = None
    for line in data.splitlines():
        line = line.strip()
        if line.startswith('cmd '):
            command = line[4:]
        elif command in LOAD | {'LC_ID_DYLIB', 'LC_RPATH'} and line.startswith(('name ', 'path ')):
            yield command, line[5:].rsplit(' (offset ', 1)[0]
            command = None


def is_system(name):
    return name.startswith(SYSTEM) and '..' not in Path(name).parts


def verify_links(directory, binaries):
    for binary in binaries:
        arch = subprocess.check_output(['/usr/bin/lipo', '-archs', str(binary)], text=True)
        if platform.machine() not in arch.split():
            raise ValueError(f'Incompatible architecture in {binary.name}: {arch.strip()}')
        for cmd, name in load_commands(binary):
            if cmd == 'LC_ID_DYLIB' and name == '@loader_path/' + binary.name:
                continue
            if cmd in LOAD:
                if is_system(name):
                    continue
                if name.startswith('@loader_path/'):
                    library = binary.parent / name.removeprefix('@loader_path/')
                    if library.is_file() and library.resolve().parent == (directory / 'lib').resolve():
                        continue
            raise ValueError(f'Non-relocatable {cmd} in {binary}: {name}')


def sign(binary):
    subprocess.run(['/usr/bin/codesign', '--force', '--sign', '-', str(binary)], check=True)
    subprocess.run(['/usr/bin/codesign', '--verify', '--strict', str(binary)], check=True)


def relocate(directory, executables, licenses):
    """Bundle the full non-system dylib closure next to the archive worker."""
    library_dir = directory / 'lib'
    libraries = {p.name: p for p in library_dir.glob('*.dylib')}
    pending = list(executables) + list(libraries.values())
    while pending:
        binary = pending.pop()
        changes = []
        for cmd, name in load_commands(binary):
            if cmd == 'LC_ID_DYLIB':
                changes += ['-id', '@loader_path/' + binary.name]
            elif cmd == 'LC_RPATH':
                # All copied imports are direct loader-relative paths.
                changes += ['-delete_rpath', name]
            elif not is_system(name):
                source = Path(name)
                if not source.is_absolute() or not source.is_file() or source.suffix != '.dylib':
                    raise ValueError(f'Cannot bundle {binary.name} dependency: {name}')
                # The Darwin Nix Apple iconv port references an external locale
                # database. The same ABI (7) is part of our macOS 14+ baseline.
                if name.startswith('/nix/store/') and source.name == 'libiconv.2.dylib' and '-libiconv-115.' in name:
                    changes += ['-change', name, '/usr/lib/libiconv.2.dylib']
                    continue
                copied = library_dir / source.name
                if source.name in libraries:
                    if libraries[source.name].resolve() != source.resolve():
                        raise ValueError(f'Conflicting runtime libraries named {source.name}')
                else:
                    shutil.copyfile(source, copied)
                    libraries[source.name] = source
                    pending.append(copied)
                changes += ['-change', name, '@loader_path/' + os.path.relpath(copied, binary.parent)]
        binary.chmod(0o755)
        if changes:
            subprocess.run(['/usr/bin/install_name_tool', *changes, str(binary)], check=True)
    dylibs = sorted(library_dir.glob('*.dylib'))
    verify_links(directory, [*executables, *dylibs])
    for binary in [*dylibs, *executables]:
        sign(binary)
    if any(p.name.startswith('libbz2.') for p in dylibs):
        shutil.copyfile(Path(__file__).with_name('package_licenses') / 'bzip2.txt', licenses / 'bzip2.txt')
