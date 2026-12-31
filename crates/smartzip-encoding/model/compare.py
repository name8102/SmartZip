"""Usage: compare.py BEFORE_PROBE AFTER_PROBE /path/to/share/locale DOMAIN"""
from pathlib import Path
import collections
import gettext
import re
import subprocess
import sys

labels = {'gb18030': 'zh_CN', 'big5': 'zh_TW', 'euc_jp': 'ja', 'cp932': 'ja',
          'cp949': 'ko', 'cp1251': 'ru', 'cp1252': 'fr', 'utf8': 'zh_CN'}
samples = []
for codec, locale in labels.items():
    with (Path(sys.argv[3]) / locale / 'LC_MESSAGES' / (sys.argv[4] + '.mo')).open('rb') as f:
        strings = gettext.GNUTranslations(f)._catalog.values()
    for s in sorted({m for text in strings for m in re.findall('[一-鿿ぁ-ヿ가-힣А-яÀ-ÿ]{2,8}', text)}):
        try:
            encoded = s.encode(codec)
        except UnicodeEncodeError:
            continue
        if encoded.decode(codec) == s:
            samples.append((codec, s, encoded.hex()))


def probe(path):
    data = ''.join(raw + '\n' for _, _, raw in samples)
    output = subprocess.run([path], input=data, text=True, stdout=subprocess.PIPE, check=True)
    return [row.split(' ', 1) for row in output.stdout.splitlines()]


counts = collections.defaultdict(collections.Counter)
for (codec, word, _), (_, old), (score, new) in zip(samples, probe(sys.argv[1]), probe(sys.argv[2]), strict=True):
    truth = ''.join('\\u{%x}' % ord(c) for c in word)
    for key in (codec, 'total'):
        counts[key].update(n=1, before=old == truth, after=new == truth,
                           fixed=old != truth == new, broken=old == truth != new,
                           changed_wrong=old != new and truth not in (old, new),
                           new_high_error=old != new and new != truth and float(score) >= .7)
for codec, values in counts.items():
    print(codec, dict(values))
