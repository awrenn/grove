"""Install the native Codex executables from a verified npm archive."""
import base64
import hashlib
from pathlib import Path
import shutil
import sys
import tarfile
import tempfile
import urllib.request

ARCHIVES = {
    "amd64": (
        "x64",
        "KI/73OqGrHmR18s7ya7E1NqV6rT0y3lxr0s8S1qR2m6zU6QRF/HlR529jALLh5vjdUnsRT4Ahoxt0axb4kY99g==",
    ),
    "arm64": (
        "arm64",
        "VnVdsS06YlDsL8OwaJjQ3xdqdJNG4i+eBJBV3LytddknzSaF/urijLzVg3ptkwvoj8C7Gn7iWpVE+y8WEaPiCg==",
    ),
}
arch, integrity = ARCHIVES[sys.argv[1]]
url = f"https://registry.npmjs.org/@openai/codex/-/codex-0.160.0-linux-{arch}.tgz"
needed = {"codex", "codex-code-mode-host"}
with tempfile.TemporaryFile() as archive:
    with urllib.request.urlopen(url, timeout=120) as response:
        shutil.copyfileobj(response, archive)
    archive.seek(0)
    if hashlib.file_digest(archive, "sha512").digest() != base64.b64decode(integrity):
        raise ValueError("Unexpected package digest")
    archive.seek(0)
    with tarfile.open(fileobj=archive, mode="r|gz") as bundle:
        for item in bundle:
            name = Path(item.name).name
            if item.isfile() and name in needed:
                path = Path("/opt/grove") / name
                with path.open("xb") as f:
                    shutil.copyfileobj(bundle.extractfile(item), f)
                path.chmod(0o755)
                needed.remove(name)
if needed:
    raise ValueError(f"Missing executables {needed}")
