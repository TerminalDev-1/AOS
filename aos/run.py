"""Build and boot the AOS UEFI image in QEMU."""

import argparse
import os
import shutil
import subprocess
import sys
import threading
from pathlib import Path

from apps import install_demo_folder, install_hello
from seed import build_seed
from bridge import PORT as BRIDGE_PORT, serve as serve_bridge

ROOT = Path(__file__).resolve().parent
OUT = ROOT / "out"
ESP = OUT / "esp"
QEMU_SHARE = Path(r"C:\Program Files\qemu\share")


def find_qemu():
    choices = [os.environ.get("QEMU_X64"), shutil.which("qemu-system-x86_64"),
               r"C:\Program Files\qemu\qemu-system-x86_64.exe"]
    for choice in choices:
        if choice and Path(choice).is_file():
            return str(choice)
    raise SystemExit("qemu-system-x86_64 not found; set QEMU_X64")


def prepare(build=True):
    code = Path(os.environ.get("AOS_UEFI_CODE", QEMU_SHARE / "edk2-x86_64-code.fd"))
    vars_template = Path(os.environ.get("AOS_UEFI_VARS", QEMU_SHARE / "edk2-i386-vars.fd"))
    if not code.is_file() or not vars_template.is_file():
        raise SystemExit("QEMU x86-64 UEFI firmware missing; set AOS_UEFI_CODE and AOS_UEFI_VARS")
    OUT.mkdir(parents=True, exist_ok=True)
    seed_image = OUT / "seed.img"
    build_seed(seed_image)
    install_hello(seed_image)
    install_demo_folder(seed_image)
    data_image = OUT / "data.img"
    if not data_image.exists():
        shutil.copy2(seed_image, data_image)
    install_hello(data_image, OUT / "HELLO.AIS")
    install_demo_folder(data_image)
    if build:
        subprocess.run(["cargo", "build", "--release", "--target", "x86_64-unknown-none"],
                       cwd=ROOT / "kernel", check=True)
        shutil.copy2(ROOT / "kernel" / "target" / "x86_64-unknown-none" / "release" / "kernel",
                     OUT / "kernel.elf")
        subprocess.run(["cargo", "build", "--release", "--target", "x86_64-unknown-uefi"],
                       cwd=ROOT, check=True)
    binary = ROOT / "target" / "x86_64-unknown-uefi" / "release" / "aos.efi"
    boot = ESP / "EFI" / "BOOT"
    boot.mkdir(parents=True, exist_ok=True)
    shutil.copy2(binary, boot / "BOOTX64.EFI")
    if build:
        from make_iso import build_iso
        build_iso(boot / "BOOTX64.EFI", seed_image, OUT / "aos.iso")
    vars_image = OUT / "uefi-vars.fd"
    shutil.copy2(vars_template, vars_image)
    return code, vars_image


def media_args(code, vars_image, data_image=None, boot_image=None, integrated=False):
    if data_image is None:
        data_image = OUT / "data.img"
    args = [
        "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code.as_posix()}",
        "-drive", f"if=pflash,unit=1,format=raw,file={vars_image.as_posix()}",
    ]
    if integrated:
        if boot_image is None:
            raise ValueError("integrated boot requires an image")
        args += ["-drive", f"if=ide,index=0,format=raw,file={boot_image.as_posix()}"]
        return args
    args += ["-drive", f"if=ide,index=0,format=raw,file={data_image.as_posix()}", "-usb"]
    if boot_image is None:
        args += ["-drive", f"if=none,id=esp,format=raw,file=fat:rw:{ESP.as_posix()}"]
    else:
        args += ["-drive", f"if=none,id=esp,format=raw,file={boot_image.as_posix()}"]
    args += ["-device", "usb-storage,drive=esp,bootindex=0"]
    return args


# Modes the EDK2 QEMU video driver offers, largest first.
VIDEO_MODES = [(2560, 1600), (2560, 1440), (1920, 1440), (1920, 1200), (1920, 1080),
               (1680, 1050), (1600, 1200), (1600, 900), (1440, 900), (1400, 1050),
               (1366, 768), (1360, 768), (1280, 1024), (1280, 960), (1280, 800),
               (1280, 768), (1280, 720), (1024, 768)]


def fitting_resolution():
    """The largest AOS resolution that fits this screen's work area 1:1, so
    QEMU never has to stretch (and blur) the picture."""
    try:
        import ctypes
        from ctypes import wintypes
        user32 = ctypes.windll.user32
        user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))
        area = wintypes.RECT()
        user32.SystemParametersInfoW(0x30, 0, ctypes.byref(area), 0)
        # Room for QEMU's title bar, menu bar and borders.
        width, height = area.right - area.left - 16, area.bottom - area.top - 72
    except (AttributeError, OSError):
        return (1280, 800)
    for mode in VIDEO_MODES:
        if mode[0] <= width and mode[1] <= height:
            return mode
    return (1024, 768)


def target_disk(size=64 * 1024 * 1024):
    """A raw disk image for AOS Setup to install onto, created blank once."""
    path = OUT / "target-disk.img"
    if not path.exists():
        with open(path, "wb") as disk:
            disk.truncate(size)
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--resolution", metavar="WxH",
                        help="AOS screen size (default: largest that fits this screen unscaled)")
    parser.add_argument("--with-disk", action="store_true",
                        help="attach out/target-disk.img (blank, 64 MB) for AOS Setup")
    boot_mode = parser.add_mutually_exclusive_group()
    boot_mode.add_argument("--installed", action="store_true",
                           help="boot the writable installed disk image")
    boot_mode.add_argument("--iso", action="store_true",
                           help="boot the read-only ISO with a temporary RAM data disk")
    boot_mode.add_argument("--boot-disk", action="store_true",
                           help="boot out/target-disk.img that AOS Setup installed")
    boot_mode.add_argument("--folder", action="store_true",
                           help="use QEMU's virtual EFI folder for development")
    args = parser.parse_args()
    args.iso = args.iso or not (args.installed or args.folder or args.boot_disk)
    code, vars_image = prepare(build=not args.skip_build)
    serial = OUT / "serial.log"
    cmd = [find_qemu(), "-machine", "pc,vmport=on", "-cpu", "qemu64", "-m", "256",
           "-vga", "std", "-net", "none", "-boot", "d" if args.iso else "c",
           "-display", "gtk,zoom-to-fit=off"]
    width, height = (tuple(int(n) for n in args.resolution.lower().split("x"))
                     if args.resolution else fitting_resolution())
    cmd += ["-fw_cfg", f"name=opt/aos/resolution,string={width}x{height}"]
    boot_image = None
    if args.installed:
        from install import DATA_PARTITION_START, build_boot_image
        boot_image = build_boot_image(ESP / "EFI" / "BOOT" / "BOOTX64.EFI",
                                      OUT / "aos-boot.img", OUT / "data.img",
                                      preserve_data=True)
        install_demo_folder(boot_image, DATA_PARTITION_START * 512)
    if args.iso:
        from make_iso import build_iso
        iso_path = OUT / "aos.iso"
        if args.skip_build or not iso_path.is_file():
            build_iso(ESP / "EFI" / "BOOT" / "BOOTX64.EFI",
                      OUT / "seed.img", iso_path)
        cmd += ["-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code.as_posix()}",
                "-drive", f"if=pflash,unit=1,format=raw,file={vars_image.as_posix()}",
                "-cdrom", str(iso_path)]
        if args.with_disk:
            cmd += ["-drive", f"if=ide,index=0,format=raw,file={target_disk().as_posix()}"]
    elif args.boot_disk:
        cmd += ["-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code.as_posix()}",
                "-drive", f"if=pflash,unit=1,format=raw,file={vars_image.as_posix()}",
                "-drive", f"if=ide,index=0,format=raw,file={target_disk().as_posix()}"]
    else:
        cmd += media_args(code, vars_image, boot_image=boot_image,
                          integrated=args.installed)
    # QEMU's USB tablet is AOS's pointer: it switches QEMU's window to
    # absolute mode on QEMU's main thread. (vmmouse does that switch on the CPU
    # thread, which can deadlock QEMU's window on Windows; it stays a fallback.)
    if "-usb" not in cmd:
        cmd.append("-usb")
    cmd += ["-device", "usb-tablet"]
    cmd += ["-serial", f"file:{serial.as_posix()}"]
    # COM2 bridge: AOS Update from GitHub.
    cmd += ["-serial", f"tcp:127.0.0.1:{BRIDGE_PORT},server=on,wait=off"]
    threading.Thread(target=serve_bridge, kwargs={"wait": 60}, daemon=True).start()
    # QMP control socket for diagnosing a stuck guest (query-status,
    # human-monitor-command "info registers") while the window is open.
    from qemu import free_port
    qmp_port = free_port()
    cmd += ["-qmp", f"tcp:127.0.0.1:{qmp_port},server=on,wait=off"]
    (OUT / "qmp.port").write_text(str(qmp_port))
    print(f"[aos] booting UEFI image at {width}x{height}; serial log: {serial}; "
          f"QMP on 127.0.0.1:{qmp_port}", flush=True)
    return subprocess.call(cmd)


if __name__ == "__main__":
    sys.exit(main())
