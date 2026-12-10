"""AOS Setup end to end: boot the live ISO with a blank disk, walk through
the Windows-style installer, then boot the installed disk on its own."""

import os
import time


from install import DATA_PARTITION_START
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

    assert mbr[0x1a0:0x1a8] == b"AOSOOBE1", "Setup did not request the first-boot OOBE"

    serial.unlink(missing_ok=True)
    extra = firmware + ["-serial", f"file:{serial.as_posix()}"]
    with Machine(None, mem=256, cpu="qemu64", boot="c", snapshot=False,
                 hda=str(disk), extra=extra) as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        log = serial.read_bytes()
        assert b"AOS FAT12 volume found on IDE" in log, "installed disk did not boot its data volume"
        assert b"AOS using writable RAM disk" not in log
        wait_log(b"AOS OOBE started")
        log = serial.read_bytes()
        assert b"AOS drivers: basic drivers only until first setup" in log
        assert b"PS/2 mouse enabled" not in log, "the mouse driver started before first setup"
        wait_log(b"AOS driver installed: PS/2 mouse")
        time.sleep(.3)
        m.screenshot(str(OUT / "oobe-devices-preview.png"))
        wait_log(b"AOS devices ready", timeout=60)
        log = serial.read_bytes()
        for driver in (b"QEMU absolute pointer", b"CMOS real-time clock"):
            assert b"AOS driver installed: " + driver in log, driver
        # This test machine has no COM2 UART, so the bridge driver finds no device.
        assert b"AOS driver skipped, no device: AOS bridge" in log
        time.sleep(.5)
        m.screenshot(str(OUT / "oobe-region-preview.png"))
        m.key("down")                       # United States
        m.key("up")                         # back to United Kingdom
        m.key("ret")
        time.sleep(.4)
        m.key("backspace")
        m.key("backspace")
        m.type("TEST")                      # AOS-TEST
        time.sleep(.3)
        m.screenshot(str(OUT / "oobe-device-preview.png"))
        m.key("ret")
        time.sleep(.4)
        m.key("ret")                        # Next stays disabled with no name.
        assert b"AOS OOBE greeting" not in serial.read_bytes()
        m.type("Talmeez Ahmad")
        time.sleep(.3)
        m.screenshot(str(OUT / "oobe-user-preview.png"))
        m.key("ret")
        wait_log(b"AOS Update service unavailable")   # No bridge in this test.
        time.sleep(.4)
        m.screenshot(str(OUT / "oobe-updates-preview.png"))
        m.key("ret")
        wait_log(b"AOS OOBE greeting")
        time.sleep(1)
        m.screenshot(str(OUT / "oobe-hi-preview.png"))
        time.sleep(3)
        m.screenshot(str(OUT / "oobe-ready-preview.png"))
        wait_log(b"AOS OOBE finished", timeout=30)
        time.sleep(1)
        m.key("meta_l")
        wait_log(b"AOS Start menu opened")
        time.sleep(.6)
        m.screenshot(str(OUT / "setup-installed-desktop.png"))
        m.key("esc")
    with open(disk, "rb") as installed:
        mbr = installed.read(512)
        assert mbr[0x1a0:0x1a8] == bytes(8), "OOBE did not clear its first-boot marker"
        installed.seek(DATA_PARTITION_START * 512)
        volume = installed.read(2880 * 512)
    assert b"user=Talmeez Ahmad\ndevice=AOS-TEST\nregion=United Kingdom\n" in volume, \
        "OOBE answers were not saved to SETTINGS.CFG"
    assert b"ps2mouse\nabsolutepointer\nclock\n" in volume, "DRIVERS.CFG was not saved"

    # Later boots go straight to the desktop with the saved profile.
    serial.unlink(missing_ok=True)
    with Machine(None, mem=256, cpu="qemu64", boot="c", snapshot=False,
                 hda=str(disk), extra=extra) as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        time.sleep(1)
        log = serial.read_bytes()
        assert b"AOS OOBE started" not in log, "OOBE ran twice"
        assert b"QEMU absolute mouse enabled" in log, "installed drivers did not start"
        m.key("meta_l")
        wait_log(b"AOS Start menu opened")
        m.type("terminal")
        m.key("ret")
        wait_log(b"AOS Start launched: Terminal")
        m.type("whoami")
        m.key("ret")
        time.sleep(.6)
        m.screenshot(str(OUT / "oobe-terminal-preview.png"))
    print(f"[PASS] AOS Setup installed onto a blank {DISK_BYTES // 2**20} MB disk, "
          "which booted on its own into the OOBE and then the desktop")


if __name__ == "__main__":
    main()
