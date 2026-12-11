"""AOS Setup end to end on a q35 (AHCI SATA) machine: boot the live ISO with a blank disk, open AOS
Setup from Start, walk through the Windows-style installer, boot the
installed disk on its own through the OOBE and the sign-in screen, then
update it with AOS Update, including the boot loader."""

import hashlib
import os
import shutil
import struct
import tempfile
import threading
import time
from pathlib import Path

from bridge import UpdateFeed, serve as serve_bridge
from install import DATA_PARTITION_START
from publish_update import publish
from run import OUT, ESP, find_qemu, prepare
from make_iso import build_iso
from qemu import Machine, free_port

NEW_VERSION = b"preview-9999"
ESP_START = 2048
ESP_DATA_LBA = ESP_START + 1 + 2 * 128 + 32


def esp_loader(disk):
    """First cluster, size and bytes of \\EFI\\BOOT\\BOOTX64.EFI on a Setup disk."""
    with open(disk, "rb") as image:
        image.seek((ESP_DATA_LBA + (3 - 2) * 2) * 512)
        directory = image.read(512)
        at = directory.find(b"BOOTX64 EFI")
        first = struct.unpack_from("<H", directory, at + 26)[0]
        size = struct.unpack_from("<I", directory, at + 28)[0]
        image.seek((ESP_DATA_LBA + (first - 2) * 2) * 512)
        return first, size, image.read(size)

WAIT_SCALE = float(os.environ.get("AOS_WAIT_SCALE", 3))
DISK_BYTES = int(os.environ.get("AOS_SETUP_DISK_MB", 64)) * 1024 * 1024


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
    # q35: a modern chipset whose disks sit on an AHCI SATA controller with no
    # legacy IDE, like real PCs, so Setup, boot and Update all go over AHCI.
    firmware = [
        "-machine", "q35",
        "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code.as_posix()}",
        "-drive", f"if=pflash,unit=1,format=raw,file={vars_image.as_posix()}",
    ]

    def wait_log(message, count=1, timeout=30):
        # QEMU on Windows can deliver far fewer timer interrupts when the host's
        # timer resolution is coarse, which slows every tick-paced step.
        began = time.time()
        deadline = began + timeout * WAIT_SCALE
        while time.time() < deadline:
            if serial.exists() and serial.read_bytes().count(message) >= count:
                if time.time() - began > 8:
                    print(f"[aos] slow step: {message.decode(errors='replace')} took {time.time() - began:.0f} s")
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
        # Install AOS opens Setup straight away, without restarting.
        wait_log(b"AOS Setup opened")
        assert b"AOS restart requested" not in serial.read_bytes(), "Install AOS restarted the PC"
        time.sleep(.6)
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

    # The data volume is FAT16 up to 2 GB and FAT32 beyond, filling the disk.
    start, total = struct.unpack_from("<II", mbr, 462 + 8)

    def volume_read(offset, size):
        with open(disk, "rb") as installed:
            installed.seek(start * 512 + offset)
            return installed.read(size)

    boot = volume_read(0, 512)
    fat32 = boot[82:90] == b"FAT32   "
    assert fat32 or boot[54:62] == b"FAT16   ", "the data volume is neither FAT16 nor FAT32"
    assert struct.unpack_from("<I", boot, 32)[0] == total, "BPB size differs from the partition"
    assert total * 512 > min(16 * 1024 * 1024, DISK_BYTES // 4), \
        f"data volume is only {total * 512} bytes"
    if DISK_BYTES > 2.2 * 2**30:
        assert fat32, "a disk over 2 GB should get a FAT32 data volume"
        assert total * 512 > DISK_BYTES * .9, "the FAT32 volume does not fill the disk"
    sectors_per_cluster = boot[13]
    reserved = struct.unpack_from("<H", boot, 14)[0]
    if fat32:
        fat_sectors = struct.unpack_from("<I", boot, 36)[0]
        root_cluster = struct.unpack_from("<I", boot, 44)[0]
        data_at = (reserved + 2 * fat_sectors) * 512
        clusters = (total - reserved - 2 * fat_sectors) // sectors_per_cluster
        fsinfo = volume_read(512, 512)
        assert fsinfo[:4] == b"RRaA" and fsinfo[484:488] == b"rrAa", "FSInfo is missing"
        free = struct.unpack_from("<I", fsinfo, 488)[0]
        assert 0 < free < clusters, f"FSInfo free count {free} of {clusters} clusters is wrong"
        assert volume_read(6 * 512, 512) == boot, "the backup boot sector differs"
    else:
        fat_sectors = struct.unpack_from("<H", boot, 22)[0]
        root_entries = struct.unpack_from("<H", boot, 17)[0]
        root_at = (reserved + 2 * fat_sectors) * 512
        data_at = root_at + root_entries * 32
    print(f"[aos] installed data volume: {total * 512 / 1048576:.0f} MB "
          f"{'FAT32' if fat32 else 'FAT16'}, {sectors_per_cluster} sectors per cluster")

    def entries(chunk):
        for at in range(0, len(chunk), 32):
            entry = chunk[at:at + 32]
            if entry[0] == 0:
                break
            if entry[0] != 0xe5 and entry[11] != 0x0f:
                cluster = struct.unpack_from("<H", entry, 26)[0]
                if fat32:
                    cluster |= struct.unpack_from("<H", entry, 20)[0] << 16
                yield entry[:11].decode("latin1"), entry[11], cluster, \
                    struct.unpack_from("<I", entry, 28)[0]

    def cluster_data(cluster, size):
        return volume_read(data_at + (cluster - 2) * sectors_per_cluster * 512, max(size, 1))

    root_chunk = cluster_data(root_cluster, 4096) if fat32 else volume_read(root_at, root_entries * 32)
    root = {name: (attrs, cluster, size) for name, attrs, cluster, size in entries(root_chunk)}
    assert "README  TXT" in root and "DOCS       " in root, \
        f"starter files missing from the new volume: {sorted(root)}"
    attrs, cluster, size = root["README  TXT"]
    assert cluster_data(cluster, size).startswith(b"AOS\r\n===\r\n"), "README.TXT was not copied"
    docs = {name: (c, z) for name, a, c, z in entries(cluster_data(root["DOCS       "][1], 512))}
    assert "GUIDE   TXT" in docs, f"the DOCS folder was not copied: {sorted(docs)}"

    # The install media never touches an installed disk: booting it with AOS
    # already on the disk stays a live session and leaves the disk untouched.
    def disk_digest():
        with open(disk, "rb") as image:
            return hashlib.sha256(image.read(160 * 2**20)).hexdigest()

    before = disk_digest()
    serial.unlink(missing_ok=True)
    with Machine(None, mem=256, cpu="qemu64", boot="d", snapshot=False,
                 hda=str(disk), extra=extra) as guarded:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        guarded.key("meta_l")
        wait_log(b"AOS Start menu opened")
        time.sleep(2)
        log = serial.read_bytes()
        assert b"AOS started from installation media" in log, "the loader did not flag the media"
        assert b"AOS data volume found in RAM" in log and b"data volume found on SATA" not in log, \
            "install media mounted the installed disk instead of staying live"
    assert disk_digest() == before, "install media wrote to the installed disk"

    # A newer release for AOS Update: this kernel and loader, marked 9999.
    kernel = (OUT / "kernel.elf").read_bytes()
    old = kernel[kernel.index(b"AOS-KERNEL-VERSION:") + 19:][:len(NEW_VERSION)]
    loader = (ESP / "EFI" / "BOOT" / "BOOTX64.EFI").read_bytes()
    feed_dir = Path(tempfile.mkdtemp(prefix="aos-setup-update-"))
    (feed_dir / "build").mkdir()
    (feed_dir / "build" / "kernel.elf").write_bytes(kernel.replace(old, NEW_VERSION))
    new_loader = loader.replace(old, NEW_VERSION)
    (feed_dir / "build" / "BOOTX64.EFI").write_bytes(new_loader)
    publish(feed_dir / "build" / "kernel.elf", feed_dir / "release",
            loader=feed_dir / "build" / "BOOTX64.EFI")
    port = free_port()
    feed = UpdateFeed(str(feed_dir / "release"))

    def machine():
        """The installed disk with the AOS bridge on COM2, as run.py boots it."""
        serial.unlink(missing_ok=True)
        threading.Thread(target=serve_bridge, args=(port,), kwargs={"feed": feed, "wait": 60},
                         daemon=True).start()
        return Machine(None, mem=256, cpu="qemu64", boot="c", snapshot=False, hda=str(disk),
                       extra=firmware + ["-serial", f"file:{serial.as_posix()}",
                                         "-serial", f"tcp:127.0.0.1:{port},server=on,wait=off"])

    with machine() as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        log = serial.read_bytes()
        assert b"AOS data volume found on SATA (AHCI)" in log, \
            "installed disk did not boot its data volume over AHCI"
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
        for driver in (b"QEMU absolute pointer", b"CMOS real-time clock", b"AOS bridge"):
            assert b"AOS driver installed: " + driver in log, driver
        time.sleep(.5)
        m.screenshot(str(OUT / "oobe-region-preview.png"))
        for _ in range(5):
            m.key("down")                   # United States ... India (UTC+5:30)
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
        wait_log(b"AOS Update available: " + NEW_VERSION)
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
    root_now = {name: (cluster, size) for name, _, cluster, size in entries(
        cluster_data(root_cluster, 4096) if fat32 else volume_read(root_at, root_entries * 32))}

    def root_file(name):
        cluster, size = root_now[name]
        return cluster_data(cluster, size)[:size]

    assert root_file("SETTINGSCFG") == b"user=Talmeez Ahmad\ndevice=AOS-TEST\nregion=India\nrole=administrator\n", \
        "OOBE answers were not saved to SETTINGS.CFG"
    assert root_file("DRIVERS CFG") == b"ps2mouse\nabsolutepointer\nclock\nbridge\n", "DRIVERS.CFG was not saved"
    first_cluster, _, installed_loader = esp_loader(disk)
    assert installed_loader == loader, "Setup did not install this build's loader"

    # Later boots open on the sign-in screen with the saved profile.
    with machine() as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        time.sleep(1)
        log = serial.read_bytes()
        assert b"AOS OOBE started" not in log, "OOBE ran twice"
        assert b"QEMU absolute mouse enabled" in log, "installed drivers did not start"
        # Welcome sign-in with the account already chosen: one press signs in.
        wait_log(b"AOS sign-in screen")
        time.sleep(.6)
        m.screenshot(str(OUT / "signin-preview.png"))
        m.key("meta_l")
        time.sleep(.3)
        assert b"AOS Start menu opened" not in serial.read_bytes(), "desktop reachable before sign-in"
        m.key("ret")
        wait_log(b"AOS signing in: Talmeez Ahmad")
        time.sleep(.5)
        m.screenshot(str(OUT / "signin-welcome-preview.png"))
        wait_log(b"AOS signed in", timeout=30)
        # The clock follows the chosen region: India is UTC+5:30 all year.
        wait_log(b"AOS local time ")
        stamp = serial.read_bytes().split(b"AOS local time ")[-1][:5].decode()
        expected = time.gmtime(time.time() + 5.5 * 3600)
        shown = int(stamp[:2]) * 60 + int(stamp[3:5])
        want = expected.tm_hour * 60 + expected.tm_min
        assert min(abs(shown - want), 1440 - abs(shown - want)) <= 3, \
            f"the clock shows {stamp} but India is {expected.tm_hour:02}:{expected.tm_min:02}"
        time.sleep(.5)
        m.key("meta_l")
        wait_log(b"AOS Start menu opened")
        m.type("terminal")
        m.key("ret")
        wait_log(b"AOS Start launched: Terminal")
        m.type("whoami")
        m.key("ret")
        time.sleep(.4)
        m.type("groups")
        m.key("ret")
        time.sleep(.6)
        m.screenshot(str(OUT / "oobe-terminal-preview.png"))
        # System Health and Files on the installed disk show the big volume.
        for opened, (query, label, shot) in enumerate((
                (b"health", b"System Health", "installed-health-preview.png"),
                (b"files", b"Files", "installed-files-preview.png"),
                (b"adisk", b"ADisk", "installed-adisk-preview.png"))):
            m.key("meta_l")
            wait_log(b"AOS Start menu opened", 2 + opened)
            m.type(query.decode())
            m.key("ret")
            wait_log(b"AOS Start launched: " + label, 1)
            time.sleep(1.4)
            m.screenshot(str(OUT / shot))
        # Update the installed system normally: kernel, restart, then the
        # new kernel finishes the update by installing the new boot loader.
        m.key("meta_l")
        wait_log(b"AOS Start menu opened", 5)
        m.type("update")
        m.key("ret")
        wait_log(b"AOS Start launched: Update")
        m.key("ret")
        wait_log(b"AOS Update available: " + NEW_VERSION)
        m.key("ret")
        wait_log(b"AOS Update ready to restart: " + NEW_VERSION, timeout=120)
        m.key("ret")
        wait_log(b"Framebuffer painted by kernel", 2, timeout=60)
        assert b"AOS kernel version " + NEW_VERSION + b" (installed by AOS Update)" \
            in serial.read_bytes(), "the loader did not boot the updated kernel"
        wait_log(b"AOS Update: boot loader is older than the kernel, updating it")
        time.sleep(1)
        m.screenshot(str(OUT / "working-on-updates-preview.png"))
        wait_log(b"AOS Update installed the boot loader", timeout=240)
        wait_log(b"AOS sign-in screen", 2)
    moved, size, updated_loader = esp_loader(disk)
    assert moved != first_cluster and updated_loader == new_loader and size == len(new_loader), \
        "the boot loader on the EFI partition was not replaced"

    # The next boot runs the new loader, whose own kernel is now current.
    with machine() as m:
        wait_log(b"Framebuffer painted by kernel", timeout=60)
        log = serial.read_bytes()
        assert b"AOS kernel version " + NEW_VERSION + b" (built into loader)" in log, \
            "the updated boot loader did not start"
        assert b"boot loader is older" not in log
        wait_log(b"AOS sign-in screen")
    shutil.rmtree(feed_dir, ignore_errors=True)
    print(f"[PASS] AOS Setup installed onto a blank {DISK_BYTES // 2**20} MB disk; it booted "
          "into the OOBE and sign-in, then updated its kernel and boot loader with AOS Update")


if __name__ == "__main__":
    main()
