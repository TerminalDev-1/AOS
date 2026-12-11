"""AOS Update end to end. Test update installs the published kernel as a
one-off test update, the loader boots it after a restart and AOS removes it
again; then a newer preview arrives over the COM2 bridge, is written to the
data volume, and the loader boots it after a restart."""

import os
import shutil
import tempfile
import threading
import time
from pathlib import Path

from run import OUT, find_qemu, media_args, prepare
from apps import install_demo_folder, install_hello
from install import build_boot_image
from publish_update import publish
from bridge import UpdateFeed, serve as serve_bridge
from qemu import Machine, free_port

NEW_VERSION = b"preview-9999"


def main():
    code, vars_image = prepare()
    kernel = (OUT / "kernel.elf").read_bytes()
    marker = b"AOS-KERNEL-VERSION:"
    at = kernel.index(marker) + len(marker)
    old = kernel[at:kernel.index(b"\0", at)]
    assert len(old) == len(NEW_VERSION), "test needs a same-length version string"
    feed_dir = Path(tempfile.mkdtemp(prefix="aos-update-"))
    newer = feed_dir / "build" / "kernel.elf"
    newer.parent.mkdir()
    newer.write_bytes(kernel[:at] + NEW_VERSION + kernel[at + len(old):])
    publish(newer, feed_dir / "release")

    data_image = OUT / "update-data.img"
    shutil.copy2(OUT / "seed.img", data_image)
    install_hello(data_image)
    install_demo_folder(data_image)
    boot_image = build_boot_image(OUT / "esp" / "EFI" / "BOOT" / "BOOTX64.EFI",
                                  OUT / "update-boot.img", data_image)
    serial = OUT / "update-serial.log"
    serial.unlink(missing_ok=True)
    os.environ["QEMU"] = find_qemu()
    port = free_port()
    extra = media_args(code, vars_image, boot_image=boot_image, integrated=True) + [
        "-serial", f"file:{serial.as_posix()}",
        "-serial", f"tcp:127.0.0.1:{port},server=on,wait=off",
    ]

    def wait_log(message, count=1, timeout=30):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if serial.exists() and serial.read_bytes().count(message) >= count:
                return
            time.sleep(.2)
        raise AssertionError(f"timed out waiting for {message!r}")

    with Machine(None, mem=256, cpu="qemu64", boot="c", snapshot=False, extra=extra) as m:
        feed = UpdateFeed(str(feed_dir / "release"))
        threading.Thread(target=serve_bridge, args=(port,), kwargs={"feed": feed},
                         daemon=True).start()
        wait_log(b"Framebuffer painted by kernel")
        assert b"AOS kernel version " + old + b" (built into loader)" in serial.read_bytes()
        m.key("meta_l")
        wait_log(b"AOS Start menu opened")
        m.type("update")
        m.key("ret")
        wait_log(b"AOS Start launched: Update")
        m.screenshot(str(OUT / "update-idle-preview.png"))
        # Test update: install, reboot into it, and AOS pulls it back out.
        m.key("t")
        wait_log(b"AOS Update test ready to restart", timeout=120)
        time.sleep(.3)
        m.screenshot(str(OUT / "update-test-restart-preview.png"))
        assert b"AOS Update installed" not in serial.read_bytes(), "the test touched the real update"
        m.key("ret")
        wait_log(b"Framebuffer painted by kernel", 2, timeout=60)
        assert b"AOS kernel version " + NEW_VERSION + b" (test update)" in serial.read_bytes(), \
            "loader did not boot the test update"
        wait_log(b"AOS Update test passed: booted the test update and removed it")
        time.sleep(1)
        m.screenshot(str(OUT / "update-test-preview.png"))
        # The next restart is back on the built-in preview.
        m.key("meta_l")
        wait_log(b"AOS Start menu opened", 2)
        m.type("terminal")
        m.key("ret")
        wait_log(b"AOS Start launched: Terminal")
        m.type("reboot")
        m.key("ret")
        wait_log(b"Framebuffer painted by kernel", 3, timeout=60)
        assert serial.read_bytes().count(b"AOS kernel version " + old + b" (built into loader)") == 2, \
            "the test update was not removed"
        m.key("meta_l")
        wait_log(b"AOS Start menu opened", 3)
        m.type("update")
        m.key("ret")
        wait_log(b"AOS Start launched: Update", 2)
        m.key("ret")
        wait_log(b"AOS Update available: " + NEW_VERSION)
        m.screenshot(str(OUT / "update-available-preview.png"))
        m.key("ret")
        wait_log(b"AOS Update ready to restart: " + NEW_VERSION, timeout=120)
        assert b"AOS Update installed KERNEL  ELF" in serial.read_bytes()
        m.screenshot(str(OUT / "update-restart-preview.png"))
        m.key("ret")
        wait_log(b"AOS restart requested")
        wait_log(b"Framebuffer painted by kernel", 4, timeout=60)
        assert b"AOS kernel version " + NEW_VERSION + b" (installed by AOS Update)" \
            in serial.read_bytes(), "loader did not boot the updated kernel"
        # The same release is now current.
        m.key("meta_l")
        wait_log(b"AOS Start menu opened", 4)
        m.type("update")
        m.key("ret")
        wait_log(b"AOS Start launched: Update", 3)
        m.key("ret")
        wait_log(b"AOS Update up to date: " + NEW_VERSION)
        time.sleep(.3)
        m.screenshot(str(OUT / "update-current-preview.png"))
    shutil.rmtree(feed_dir, ignore_errors=True)
    print(f"[PASS] AOS Update: test update booted and removed; {old.decode()} -> "
          f"{NEW_VERSION.decode()} over the bridge, written to FAT12 and booted by the loader")


if __name__ == "__main__":
    main()
