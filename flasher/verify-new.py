"""Require a valid Airwaves OS signature before publishing new catalog entries."""
from pathlib import Path
import json
import re
import subprocess
import tempfile

root = Path(__file__).resolve().parents[1]
old = json.loads(subprocess.check_output(["git", "show", "HEAD:flasher/catalog.json"], cwd=root))
current = json.loads((root / "flasher/catalog.json").read_bytes())
remaining = {i["id"]: i for i in old["images"]}
manifests = {}
for image in current["images"]:
    previous = remaining.pop(image["id"], None)
    if previous:
        # A newer release can change only the previous latest flag.
        if {**previous, "latest": None} != {**image, "latest": None}:
            raise SystemExit(f"Changed asset {image['id']}")
        continue
    url, name = image["url"].rsplit("/", 1)
    if not re.fullmatch(r"https://github\.com/airframesio/airwaves-os/releases/download/v?\d+\.\d+\.\d+(?:-dev|-beta)?", url):
        raise SystemExit("Unexpected release URL")
    if url not in manifests:
        with tempfile.TemporaryDirectory() as tmp:
            for file in ["SHA256SUMS", "SHA256SUMS.minisig"]:
                subprocess.run(["curl", "--proto", "=https", "-fsSL", "--retry", "3", "--max-time", "30",
                                "--max-filesize", "1048576", "-o", file, f"{url}/{file}"], cwd=tmp, check=True)
            subprocess.run(["minisign", "-Vm", "SHA256SUMS", "-p", root / "netinstall/minisign.pub"], cwd=tmp, check=True)
            tag = url.rsplit("/", 1)[1]
            if (Path(tmp) / "SHA256SUMS.minisig").read_text().splitlines()[2] != f"trusted comment: Airwaves OS {tag} SHA256SUMS":
                raise SystemExit(f"Unexpected signed release tag {tag}")
            manifests[url] = [line.split() for line in (Path(tmp) / "SHA256SUMS").read_text().splitlines()]
    matching = [row for row in manifests[url] if len(row) == 2 and row[1] == name]
    if matching != [[image["downloadSha256"], name]]:
        raise SystemExit(f"Missing, ambiguous or mismatched signed checksum for {name}")
if remaining:
    raise SystemExit("Catalog lost existing images")
print(f"Verified additions from {len(manifests)} signed releases")
