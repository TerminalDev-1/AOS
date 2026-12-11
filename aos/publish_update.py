"""Publish the built kernel as an AOS Update release in the repository.

Copies aos/out/kernel.elf to updates/KERNEL.ELF and writes
updates/manifest.json with the kernel's version, size and SHA-256. Commit
and push the updates/ folder; AOS Update on every machine then sees the
release through the host bridge, with no rebuild of the ISO needed.
AOS ships previews only: bump the preview build number in
aos/kernel/src/update.rs (AOS_VERSION_MARKER) before publishing a new one.
"""

import hashlib
import json
import re
import shutil
from pathlib import Path

ROOT = Path(__file__).resolve().parent
UPDATES = ROOT.parent / "updates"


def kernel_version(elf: bytes) -> str:
    match = re.search(rb"AOS-KERNEL-VERSION:(preview-\d{4,6})\0", elf)
    if not match:
        raise SystemExit("kernel.elf has no AOS version marker; build AOS first")
    return match.group(1).decode()


LOADER = ROOT / "out" / "esp" / "EFI" / "BOOT" / "BOOTX64.EFI"


def publish(kernel=ROOT / "out" / "kernel.elf", updates=UPDATES, version=None, loader=LOADER):
    data = kernel.read_bytes()
    version = version or kernel_version(data)
    updates.mkdir(parents=True, exist_ok=True)
    shutil.copy2(kernel, updates / "KERNEL.ELF")
    manifest = {
        "version": version,
        "files": [{"name": "KERNEL.ELF", "path": "KERNEL.ELF", "size": len(data),
                   "sha256": hashlib.sha256(data).hexdigest()}],
    }
    if loader is not None:
        # The boot loader (it embeds the kernel it was built with). Listed
        # apart from "files": the kernel installs it after restarting.
        image = loader.read_bytes()
        shutil.copy2(loader, updates / "BOOTX64.EFI")
        manifest["loader"] = {"name": "BOOTX64.EFI", "path": "BOOTX64.EFI", "size": len(image),
                              "sha256": hashlib.sha256(image).hexdigest()}
    (updates / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return manifest


def main():
    manifest = publish()
    print(f"[aos] update {manifest['version']} written to {UPDATES}; commit and push it")


if __name__ == "__main__":
    main()
