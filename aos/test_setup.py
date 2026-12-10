"""AOS Setup end to end: boot the live ISO with a blank disk, walk through
the Windows-style installer, then boot the installed disk on its own."""

import os
import time

from PIL import Image

from run import OUT, ESP, find_qemu, prepare
from make_iso import build_iso
from qemu import Machine

DISK_BYTES = 64 * 1024 * 1024


def main():
    code, vars_image = prepare()
    iso = build_iso(ESP / "EFI" / "BOOT" / "BOOTX64.EFI", OUT / "seed.img",
                    OUT / "test-aos.iso")
    disk = OUT / "setup-disk.img"
    with open(disk, "wb") as blank:
        blank.truncate(DISK_BYTES)
    serial = OUT / "setup-serial.log"
    serial.unlink(missing_ok=True)
    os.environ["QEMU"] = find_qemu()
    firmware = [
        "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code.as_posix()}",
        "-drive", f"if=pflash,unit=1,format=raw,file={vars_image.as_posix()}",
    ]

    def wait_log(message, count=1, timeout=30):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if serial.exists() and serial.read_bytes().count(message) >= count:
                return
            time.sleep(.2)
        raise AssertionError(f"timed out waiting for {message!r}")

    extra = firmware + ["-cdrom", str(iso), "-serial", f"file:{serial.as_posix()}"]
    with Machine(None, mem=256, cpu="qemu64", boot="d", snapshot=False,
                 hda=str(disk), extra=extra) as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        assert b"AOS using writable RAM disk from boot media" in serial.read_bytes(), \
            "a blank disk should leave the live session on the RAM volume"
        m.key("meta_l")
        wait_log(b"AOS Start menu opened")
        m.type("setup")
        m.key("ret")
        wait_log(b"AOS Setup opened")
        time.sleep(.4)
        m.screenshot(str(OUT / "setup-language-preview.png"))
        m.key("ret")
        time.sleep(.4)
        m.screenshot(str(OUT / "setup-install-now-preview.png"))
        m.key("ret")
        time.sleep(.4)
        m.key("ret")          # Next stays disabled until the terms are accepted.
        time.sleep(.2)
        m.screenshot(str(OUT / "setup-license-preview.png"))
        m.key("spc")
        time.sleep(.3)
        m.screenshot(str(OUT / "setup-license-accepted-preview.png"))
        m.key("ret")
        time.sleep(.5)
        m.screenshot(str(OUT / "setup-disk-preview.png"))
        assert b"AOS Setup installing" not in serial.read_bytes()
        m.key("ret")
        wait_log(b"AOS Setup installing to drive 0")
        time.sleep(.3)
        m.screenshot(str(OUT / "setup-installing-preview.png"))
        wait_log(b"AOS Setup finished installing", timeout=180)
        time.sleep(1.5)
        m.screenshot(str(OUT / "setup-restart-preview.png"))
    with open(disk, "rb") as installed:
        mbr = installed.read(512)
    assert mbr[510:512] == b"\x55\xaa" and mbr[446 + 4] == 0xef and mbr[462 + 4] == 0x01, \
        "Setup did not write the AOS partition table"

    serial.unlink(missing_ok=True)
    extra = firmware + ["-serial", f"file:{serial.as_posix()}"]
    with Machine(None, mem=256, cpu="qemu64", boot="c", snapshot=False,
                 hda=str(disk), extra=extra) as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        log = serial.read_bytes()
        assert b"AOS FAT12 volume found on IDE" in log, "installed disk did not boot its data volume"
        assert b"AOS using writable RAM disk" not in log
        time.sleep(1)
        m.screenshot(str(OUT / "setup-installed-desktop.png"))
        with Image.open(OUT / "setup-installed-desktop.png") as shot:
            assert shot.size[0] >= 640
    print(f"[PASS] AOS Setup installed onto a blank {DISK_BYTES // 2**20} MB disk, "
          "which then booted on its own")


if __name__ == "__main__":
    main()
