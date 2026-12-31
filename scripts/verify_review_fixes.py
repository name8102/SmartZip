#!/usr/bin/env python3
"""Real backend regressions for history reuse, credential evidence and CLI prompts."""
import argparse
import errno
import io
import json
import os
from pathlib import Path
import pty
import select
import shutil
import signal
import sqlite3
import subprocess
import stat
import sys
import tarfile
import tempfile
import time
import zipfile


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('binary', type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve()
    seven = shutil.which('7z') or shutil.which('7zz')
    assert seven, '7z or 7zz required to generate encrypted test fixtures'
    library_name = '7z.dll' if sys.platform == 'win32' else '7z.dylib' if sys.platform == 'darwin' else '7z.so'
    candidates = ([Path(os.environ['SMARTZIP_7Z_LIBRARY'])] if os.environ.get('SMARTZIP_7Z_LIBRARY') else
                  [binary.parent / library_name, binary.parent / 'lib' / library_name,
                   binary.parent.parent / 'lib/smartzip' / library_name])
    library = next((path.resolve() for path in candidates if path.is_file()), None)
    if library is None:
        raise SystemExit('REQUIRED: native 7-Zip library; set SMARTZIP_7Z_LIBRARY or use a packaged runtime')
    checks = []
    with tempfile.TemporaryDirectory(prefix='smartzip-review-fixes-') as tmp:
        root = Path(tmp)
        config = root / 'config.toml'
        config.write_text('schema_version = 1\ndefaults_version = 2\n[backends]\nauto_discover = false\n[[backends.installations]]\nid = "seven"\nfamily = "seven-zip-library"\npath = ' + json.dumps(str(library)) + '\n')
        db = root / 'state.db'
        env = dict(os.environ, XDG_DATA_HOME=str(root/'data'), XDG_CONFIG_HOME=str(root/'config'))
        base = [str(binary), '--config', str(config), '--db', str(db)]

        def run(arguments, settings=(), expected=0, *, password=None):
            command = base + [x for setting in settings for x in ['--set', setting]] + list(map(str, arguments))
            if password is not None:
                command.append('--password-stdin')
            result = subprocess.run(command, input='' if password is None else password + '\n', capture_output=True, text=True, env=env, timeout=30)
            if password is not None:
                assert password not in result.stdout and password not in result.stderr
            assert result.returncode == expected, (command, result.returncode, result.stderr, result.stdout[:1000])
            return json.loads(result.stdout) if '--json' in arguments else result

        archive = root/'sample.zip'
        with zipfile.ZipFile(archive, 'w') as z:
            z.writestr('file.txt', 'history regression')
        on = ['extraction.reuse.history="skip"']
        run(['list', archive, '--json'], password='not-a-password')
        with sqlite3.connect(db) as connection:
            assert connection.execute('SELECT COUNT(*) FROM archive_passwords').fetchone()[0] == 0
        first = root/'first'
        report = run(['extract', archive, '--output', first, '--json'])
        assert report['processed_count'] == 1, report
        shutil.rmtree(first)
        pending = run(['extract', archive, '--output', root/'second', '--json'], expected=3)
        assert pending['pending_decision_count'] == 1 and pending['processed_count'] == 0, pending
        skipped = run(['extract', archive, '--output', root/'skip', '--json'], on)
        assert skipped['history_duplicate_skipped_count'] == 1 and skipped['processed_count'] == 0, skipped
        assert skipped['duplicates'][0]['output'] == str(first.resolve() / 'sample')
        report = run(['extract', archive, '--output', first, '--force', '--json'])
        assert report['processed_count'] == 1, report
        report = run(['extract', archive, '--output', first, '--force', '--json'])
        assert report['processed_count'] == 0 and report['archive_results'][0]['incremental'] == 1, report
        with sqlite3.connect(db) as connection:
            connection.execute("DELETE FROM tasks WHERE kind = 'extract'")
        report = run(['extract', archive, '--output', root/'after-clear', '--json'], on)
        assert report['history_duplicate_skipped_count'] == 1, report
        report = run(['extract', archive, '--output', root/'no-memory', '--json'], on + ['state.known_files="off"'])
        assert report['processed_count'] == 1, report
        checks.append('separate history duplicate decisions, incremental targets, and task history deletion')

        # Visible encrypted directories do not verify the supplied/library password.
        encrypted_zip = root/'encrypted-visible.zip'
        zip_source = root/'encrypted-source.txt'
        zip_source.write_text('verified encrypted payload')
        subprocess.run([seven, 'a', '-tzip', '-pactual-password', str(encrypted_zip), str(zip_source)], check=True, stdout=subprocess.DEVNULL)
        with sqlite3.connect(db) as connection:
            connection.execute("INSERT INTO passwords(value, source) VALUES ('wrong-library-password', 'test')")
        run(['list', encrypted_zip, '--no-empty', '--json'])
        with sqlite3.connect(db) as connection:
            assert connection.execute('SELECT COUNT(*) FROM archive_passwords').fetchone()[0] == 0
            assert connection.execute("SELECT COUNT(*) FROM archive_results f JOIN tasks t ON f.task_id=t.id WHERE t.kind='list' AND (f.password_id IS NOT NULL OR f.has_password != 0)").fetchone()[0] == 0
        checks.append('listing a visible encrypted ZIP does not bind a wrong library password')

        tar = root/'links.tar'
        with tarfile.open(tar, 'w') as archive:
            for name, kind, link, payload, mode in [
                ('docs', tarfile.DIRTYPE, '', b'', 0o750),
                ('docs/item', tarfile.REGTYPE, '', b'verified', 0o644),
                ('alias', tarfile.SYMTYPE, 'docs/item', b'', 0o777),
                ('same', tarfile.LNKTYPE, 'docs/item', b'', 0o644),
                ('escape', tarfile.SYMTYPE, '../../outside', b'', 0o777),
            ]:
                member = tarfile.TarInfo(name)
                member.type, member.linkname, member.size, member.mode = kind, link, len(payload), mode
                member.mtime = 1234567890
                archive.addfile(member, io.BytesIO(payload))
        out = root/'links'
        report = run(['extract', tar, '--output', out, '--layout', 'raw', '--manifest', '--json'], expected=2)
        target = out/'links'
        assert (target/'alias').readlink() == Path('docs/item')
        assert (target/'same').stat().st_ino == (target/'docs/item').stat().st_ino
        assert stat.S_IMODE((target/'docs').stat().st_mode) == 0o750
        assert (target/'docs').stat().st_mtime == 1234567890
        assert not os.path.lexists(target/'escape')
        failures = report['archive_results'][0]['member_failures']
        assert [(f['index'], f['category']) for f in failures] == [(4, 'unsafe_path')], failures

        zip_links = root/'zip-links.zip'
        with zipfile.ZipFile(zip_links, 'w') as archive:
            archive.writestr('target', b'verified')
            symlink = zipfile.ZipInfo('alias')
            symlink.create_system = 3
            symlink.external_attr = (stat.S_IFLNK | 0o777) << 16
            archive.writestr(symlink, b'target')
        run(['extract', zip_links, '--output', out, '--layout', 'raw', '--json'])
        assert (out/'zip-links/alias').readlink() == Path('target')
        checks.append('verified TAR and ZIP links, TAR directory attributes, and per-member escape errors')

        # A component is shortened earlier; this exercises the actual platform
        # whole-path limit instead of treating all large archive names as errors.
        long_zip = root/'long-path.zip'
        with zipfile.ZipFile(long_zip, 'w') as archive:
            archive.writestr('verified.txt', b'kept')
            archive.writestr('/'.join(['d'*220]*22 + ['leaf']), b'not allowed')
        report = run(['extract', long_zip, '--output', out, '--layout', 'raw', '--manifest', '--json'], expected=2)
        assert (out/'long-path/verified.txt').read_bytes() == b'kept'
        failures = report['archive_results'][0]['member_failures']
        assert any(f['index'] == 1 and f['category'] == 'name_too_long' for f in failures), failures
        checks.append('real path limit reports name_too_long with a member index and retains verified neighbors')

        solid = root/'selected.7z'
        solid_inputs = root/'solid-inputs'
        solid_inputs.mkdir()
        for name in ('a.txt', 'b.txt', 'c.txt'):
            (solid_inputs/name).write_text((name + ' solid contents ') * 500)
        subprocess.run([seven, 'a', '-ms=on', str(solid), 'a.txt', 'b.txt', 'c.txt'],
                       cwd=solid_inputs, check=True, stdout=subprocess.DEVNULL)
        selected = root/'selected-output'
        report = run(['extract', solid, '--output', selected, '--layout', 'raw',
                      '--member', '2', '--manifest', '--json'])
        manifest = report['archive_results'][0]['manifest']
        assert sorted((m['index'], m['original'], m['status'], m['present'], m['deliver'])
                      for m in manifest) == [
            (0, 'a.txt', 'filtered', False, False),
            (1, 'b.txt', 'filtered', False, False),
            (2, 'c.txt', 'written', True, True),
        ], manifest
        assert (selected/'selected/c.txt').read_bytes() == (solid_inputs/'c.txt').read_bytes()
        assert [p.relative_to(selected).as_posix() for p in selected.rglob('*') if p.is_file()] == ['selected/c.txt']
        checks.append('selective solid decoding does not publish preceding members')

        legacy = root/'legacy.zip'
        raw_name = '测试文件.txt'.encode('gbk')
        placeholder = 'q' * len(raw_name)
        with zipfile.ZipFile(legacy, 'w') as z:
            z.writestr(placeholder, 'legacy contents')
        legacy.write_bytes(legacy.read_bytes().replace(placeholder.encode(), raw_name))
        previews = run(['enc', legacy, '--json'])
        sample, = previews['samples']
        assert sample['raw_hex'] == raw_name.hex() and sample['selected'] == '测试文件.txt', sample
        candidates = sample['candidates']
        assert len({row['name'] for row in candidates}) == len(candidates) > 1, candidates
        gbk = next(row for row in candidates if row['name'] == '测试文件.txt')
        assert any(t == {'op': 'decode', 'encoding': 'GBK'}
                   for t in [gbk['transform'], *gbk.get('aliases', [])]), gbk
        run(['list', legacy, '--pick-encoding', '--non-interactive'], expected=1)
        checks.append('encoding candidates produce distinct decoded names; noninteractive picker fails explicitly')

        # PTY supplies terminal stdin while stdout remains machine-readable separately.
        data = root/'secret.txt'
        data.write_text('encrypted content')
        protected = root/'secret.7z'
        subprocess.run([seven, 'a', '-pfixture-secret', '-mhe=on', str(protected), str(data)], check=True, stdout=subprocess.DEVNULL)

        # The header password is valid even if no data needs to be written.
        header_only = root/'headers'
        (header_only/'secret').mkdir(parents=True)
        shutil.copyfile(data, header_only/'secret'/data.name)
        report = run(['extract', protected,
                      '--layout', 'raw', '--output', header_only, '--manifest', '--json'], password='fixture-secret')
        assert report['archive_results'][0]['incremental'] == 1, report
        # A different, valid header is learned even when root output conflicts
        # prevent any member from being extracted.
        blocked = root/'blocked.7z'
        subprocess.run([seven, 'a', '-pblocked-secret', '-mhe=on', str(blocked), str(data)],
                       check=True, stdout=subprocess.DEVNULL)
        (header_only/'blocked').mkdir()
        (header_only/'blocked'/data.name).write_text('conflict')
        report = run(['extract', blocked, '--layout', 'raw',
                      '--output', header_only, '--on-conflict', 'skip', '--json'], expected=1, password='blocked-secret')
        assert report['archive_results'][0]['written'] == 0, report
        with sqlite3.connect(db) as connection:
            row = connection.execute("SELECT k.last_success_at FROM archive_passwords a "
                "JOIN known_archives k USING (sample_hash,size) JOIN passwords p ON p.id=a.password_id "
                "WHERE p.value='blocked-secret'").fetchone()
            assert row == (None,), row
        checks.append('opening encrypted headers records a credential even when publication is skipped')

        def interactive(command, replies, cancel=False):
            master, slave = pty.openpty()
            process = subprocess.Popen(base + ['--set', 'passwords.mode="manual"'] + list(map(str, command)), stdin=slave, stdout=subprocess.PIPE, stderr=slave, env=env)
            os.close(slave)
            transcript = bytearray()
            sent = 0
            deadline = time.monotonic() + 15
            try:
                while process.poll() is None and time.monotonic() < deadline:
                    if select.select([master], [], [], 0.1)[0]:
                        try:
                            chunk = os.read(master, 65536)
                        except OSError as exc:
                            if exc.errno != errno.EIO:
                                raise
                            # Linux reports EIO at PTY hangup; other systems return EOF.
                            break
                        if not chunk:
                            break
                        transcript.extend(chunk)
                        # English CLI password prompt ends in ': ' and does not echo secrets.
                        if b'Enter password (or press Enter to skip): ' in transcript:
                            if cancel:
                                process.send_signal(signal.SIGINT)
                                cancel = False
                                transcript.clear()
                            elif sent < len(replies):
                                os.write(master, replies[sent].encode() + b'\n')
                                sent += 1
                                transcript.clear()
                # The slave can close before the child becomes waitable. Drain stdout
                # and reap it within the original deadline, without logging PTY input.
                try:
                    stdout, _ = process.communicate(timeout=max(0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    raise AssertionError(('prompt timeout', command[0], 'replies sent', sent,
                                          'pending PTY bytes', len(transcript))) from None
                for reply in replies:
                    assert reply.encode() not in stdout, ('credential on stdout', command[0])
                return process.returncode, stdout.decode(), sent
            finally:
                if process.poll() is None:
                    process.kill()
                process.wait()
                os.close(master)
                process.stdout.close()

        code, _, sent = interactive(['list', protected], ['wrong-first', 'fixture-secret'])
        assert code == 0 and sent == 2, (code, sent)
        code, _, _ = interactive(['list', protected], [], cancel=True)
        assert code == 130, code
        code, stdout, sent = interactive(['extract', protected, '--force', '--output', root/'interactive'], ['wrong-first', 'fixture-secret'])
        assert code == 0 and sent == 2, (code, sent, stdout)
        assert 'Password' not in stdout and 'Extracting' not in stdout, stdout
        code, _, sent = interactive(['test', protected, '--diagnose', 'off'], ['wrong-first', 'fixture-secret'])
        assert code == 0 and sent == 2, (code, sent)
        checks.append('PTY list/extract/test wrong-then-correct retry, list Ctrl+C=130, progress stays off stdout')
    print(json.dumps({'passed': len(checks), 'checks': checks}, ensure_ascii=False, indent=2))


if __name__ == '__main__':
    main()
