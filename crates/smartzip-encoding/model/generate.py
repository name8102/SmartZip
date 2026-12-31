"""Generate aggregate, quantized single-character counts; no messages are stored."""
import collections
import gettext
import hashlib
from pathlib import Path
import struct
import sys

hashes = {
    'zh_CN': '4959100884681175d1ae6e67786896de151acacece95ab82bb9b63fcfc5ecb87',
    'zh_TW': '8389850746adfc62ba75b625df500100b30ae61e87ca078d6a6f404d4292481e',
    'ja': 'a07f1637ab35de3e5d8039c49e8a9febe19ca288eed4614cfafca62ea242856e',
    'ko': 'e030171c1e4332d05c7ddb726b6ef2941eb756181dc354d0b9c21ff231d24507',
}

weights = collections.Counter()
for index, (locale, digest) in enumerate(hashes.items()):
    path = Path(sys.argv[1]) / locale / 'LC_MESSAGES/gtk40.mo'
    if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
        raise ValueError(f'{path}: expected GTK 4.24.1, sha256 {digest}')
    with path.open('rb') as f:
        messages = gettext.GNUTranslations(f)._catalog.values()
    counts = collections.Counter(ord(c) for text in messages for c in text if 127 < ord(c) <= 65535)
    for point, count in counts.items():
        weights[point] |= min(7, (count + 1).bit_length() - 1) << (3 * index)

Path(__file__).with_name('profile.bin').write_bytes(
    b''.join(struct.pack('<HH', point, w) for point, w in sorted(weights.items()))
)
