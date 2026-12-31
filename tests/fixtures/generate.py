# /// script
# dependencies = ["py7zr==1.1.5", "pyzipper==0.4.0"]
# ///
"""Recreate the small engine corpus. Run with uv, not during normal tests."""
import gzip
import io
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import zipfile

import py7zr
import pyzipper

OUT = Path(__file__).resolve().parent


def save(name, data):
    (OUT / name).write_bytes(data)


def zip_bytes(entries):
    output = io.BytesIO()
    with zipfile.ZipFile(output, 'w') as z:
        for name, data in entries.items():
            z.writestr(zipfile.ZipInfo(name), data, zipfile.ZIP_DEFLATED)
    return output.getvalue()


def legacy_zip(label, entries):
    # Equal-width placeholders let zipfile own deflate, CRC and offsets.
    # Only the local and central directory names are changed; bit 11 stays clear.
    headers = {chr(65 + i) * len(name.encode(label)): name.encode(label)
               for i, name in enumerate(entries)}
    archive = zip_bytes(dict(zip(headers, entries.values(), strict=True)))
    for placeholder, raw in headers.items():
        assert archive.count(placeholder.encode()) == 2
        archive = archive.replace(placeholder.encode(), raw)
    with zipfile.ZipFile(io.BytesIO(archive)) as z:
        assert [z.read(row) for row in z.infolist()] == list(entries.values())
    return archive


def seven(name, content, password=None):
    output = io.BytesIO()
    with py7zr.SevenZipFile(output, 'w', password=password) as archive:
        archive.writestr(content, name)
    return output.getvalue()


def tar_gz(name, leaf, data):
    tar = io.BytesIO()
    with tarfile.open(fileobj=tar, mode='w') as archive:
        info = tarfile.TarInfo(leaf)
        info.size = len(data)
        archive.addfile(info, io.BytesIO(data))
    output = io.BytesIO()
    with gzip.GzipFile(name + '.tar', mode='wb', fileobj=output, mtime=0) as stream:
        stream.write(tar.getvalue())
    return output.getvalue()


def nested():
    save('nested_zip_in_zip.zip', zip_bytes({'inner.zip': zip_bytes({'hello.txt': b'Hello from inner zip!\n'})}))
    save('nested_7z_in_zip.zip', zip_bytes({'inner.7z': seven('data.txt', b'Data in 7z archive\n')}))
    third = zip_bytes({'deep.txt': b'This is really deep!\n'})
    save('nested_multi_level.zip', zip_bytes({'L2.zip': zip_bytes({'L3.zip': third})}))
    save('nested_mixed_formats.zip', zip_bytes({
        'a.zip': zip_bytes({'a_inside.txt': b'Inside a.zip\n'}),
        'b.7z': seven('b_inside.txt', b'Inside b.7z\n'),
        'c.tar.gz': tar_gz('c', 'c_inside.txt', b'Inside c.tar.gz\n'),
    }))
    # A published archive path cannot also be its child's output directory.
    inner = tar_gz('real_tar', 'leaf_rt.txt', b'leaf content from real_tar\n')
    save('real_tar.tar.gz', inner)
    save('zip_containing_real_tar_gz.zip', zip_bytes({'real_tar.tar.gz': inner}))
    leaf = zip_bytes({'zip_inner_leaf.txt': b'leaf from inner zip\n'})
    save('zip_inner_zip.zip', zip_bytes({'zip_inner_zip.zip': leaf}))


def encodings():
    save('enc_gbk.zip', legacy_zip('gbk', {
        '中文文件名测试.txt': b'GBK ZIP content\n', '压缩包说明文档.doc': b'GBK doc\n',
    }))
    save('enc_sjis.zip', legacy_zip('shift_jis', {
        '日本語ファイル名テスト.txt': b'Shift_JIS ZIP\n', '資料/会議メモ.docx': b'Shift_JIS doc\n',
    }))
    save('enc_euckr.zip', legacy_zip('euc_kr', {
        '한글파일이름.txt': b'EUC-KR ZIP\n', '보고서_2024.hwp': b'EUC-KR doc\n',
    }))
    save('enc_big5.zip', legacy_zip('big5', {
        '繁體中文檔案名稱.txt': b'Big5 ZIP\n', '會議記錄.doc': b'Big5 doc\n',
    }))
    save('enc_utf8.zip', zip_bytes({
        '中文文件名测试.txt': b'UTF-8 ZIP\n', '日本語テスト.txt': b'UTF-8 ZIP\n',
        '한국어테스트.txt': b'UTF-8 ZIP\n', 'English_File.txt': b'Normal English\n',
    }))


def passwords():
    for archive, password, name, content in [
        ('pass_cn.zip', '中文密码123', '文档.txt', '这是中文密码保护的 zip 文件内容。\n'),
        ('pass_kr.zip', '한국어비밀번호', '문서.txt', '한국어 비밀번호로 보호된 zip 파일.\n'),
        ('pass_emoji.zip', '🔒Secret!密码', 'readme.txt', 'Emoji + mixed language password!\n'),
        ('pass_rtl.zip', 'עברית-123', 'readme.txt', 'Right-to-left password archive.\n'),
    ]:
        with pyzipper.AESZipFile(OUT / archive, 'w', compression=pyzipper.ZIP_DEFLATED,
                                 encryption=pyzipper.WZ_AES) as z:
            z.setpassword(password.encode())
            z.writestr(name, content.encode())
    save('pass_jp.7z', seven('ファイル.txt', '日本語のパスワードで保護された7zです。\n'.encode(), '日本語パスワード'))
    if shutil.which('ffmpeg'):
        with tempfile.TemporaryDirectory() as root:
            video = Path(root) / 'tiny.mp4'
            subprocess.run(['ffmpeg', '-loglevel', 'error', '-f', 'lavfi', '-i', 'color=c=blue:s=32x32:d=0.1',
                            '-c:v', 'libx264', '-preset', 'ultrafast', '-t', '0.3', video], check=True)
            save('video_7z_pass.mp4', video.read_bytes() + seven('secret.txt', b'Secret in video!\n', 'video-pass'))
    else:
        print('ffmpeg not found: leaving video_7z_pass.mp4 unchanged')


if __name__ == '__main__':
    nested()
    encodings()
    passwords()
