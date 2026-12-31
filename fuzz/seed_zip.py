"""Bootstrap the local corpus with small, deterministic ZIP and ZIP64 files."""

from io import BytesIO
from pathlib import Path
import zipfile

corpus = Path(__file__).parent / "corpus" / "zip"
corpus.mkdir(parents=True, exist_ok=True)
for kind in ("zip", "zip64"):
    if kind == "zip64":
        zipfile.ZIP64_LIMIT = 0
    stream = BytesIO()
    with zipfile.ZipFile(stream, "w") as archive:
        archive.writestr(zipfile.ZipInfo("a"), b"PK\x03\x04PK\x05\x06")
    data = stream.getvalue()
    (corpus / kind).write_bytes(data)
    (corpus / f"{kind}-truncated").write_bytes(data[:-1])
    (corpus / f"{kind}-twice").write_bytes(data * 2)
