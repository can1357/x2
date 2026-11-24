"""Files the corpus tools download once into ``target/corpus-cache/`` and reuse offline."""

import hashlib
import tempfile
from http.client import HTTPException
from pathlib import Path
from urllib.request import urlopen

import oracle


def save(path: Path, data: bytes) -> None:
    """Write ``path`` atomically: readers see the old file or the whole new one, never part of it."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as staging:
        temporary = Path(staging) / path.name
        temporary.write_bytes(data)
        temporary.replace(path)


def fetch(url: str, path: Path, sha256: str | None = None) -> Path:
    """``path``, downloaded from ``url`` unless already there (with the SHA-256 ``sha256`` when
    given). Dies when the download fails or its SHA-256 differs from ``sha256``."""
    if path.is_file() and (sha256 is None or hashlib.sha256(path.read_bytes()).hexdigest() == sha256):
        return path
    try:
        with urlopen(url, timeout=30) as response:
            data = response.read()
    except (OSError, HTTPException) as error:
        oracle.die(f"cannot prepare {url}: {error}")
    if sha256 is not None and (found := hashlib.sha256(data).hexdigest()) != sha256:
        oracle.die(f"{url} changed upstream: SHA-256 {found}, pinned {sha256}")
    save(path, data)
    return path
