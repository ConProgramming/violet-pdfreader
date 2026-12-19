#!/usr/bin/env python3
"""Replace the PDF Reader's current document with original PDF bytes on a chosen emulator."""
import argparse
import hashlib
import fcntl
import subprocess
import sys
import tempfile
from pathlib import Path

LIMIT = 16 * 1024 * 1024
APP = "pdfreader"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--support-dir", type=Path, required=True)
    parser.add_argument("--violet-cli", type=Path, required=True, help="Violet's tools/violet_emu.py")
    parser.add_argument("--validator", type=Path, required=True, help="Host PDF Reader executable")
    options = parser.parse_args()

    def ctl(*args):
        subprocess.run([sys.executable, str(options.violet_cli), "ctl", "--support-dir",
                        str(options.support_dir), *map(str, args)], check=True)

    with options.source.open("rb") as source:
        data = source.read(LIMIT + 1)
    if len(data) > LIMIT or b"%PDF-" not in data[:1024]:
        parser.error("Select an original PDF under the 16 MiB transfer limit.")
    token = hashlib.sha256(data).hexdigest()[:16]
    # Serialize concurrent imports for the same explicitly selected emulator profile.
    profile = options.support_dir.resolve(strict=True)
    with (profile / "pdfreader-import.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        with tempfile.TemporaryDirectory(prefix="pdfreader-import-") as temporary:
            folder = Path(temporary)
            raw = folder / "document.pdf"
            marker = folder / "current.txt"
            raw.write_bytes(data)
            marker.write_text(token, encoding="ascii")
            # Validate the exact staged bytes before publishing an import pointer.
            subprocess.run([str(options.validator), "--validate", str(raw)], check=True)
            ctl("data", "push", APP + "." + token, raw)
            ctl("data", "push", APP + ".doc", marker)
            ctl("apps", "launch", APP)
    print(f"Imported {len(data):,} original PDF bytes. Tap Reload if the reader is open.")


if __name__ == "__main__":
    main()
