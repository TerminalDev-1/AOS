# AOS

AOS is an experimental 64-bit x86-64 operating system that boots through UEFI.
It has a freestanding Rust kernel and a full-colour desktop with AOS's own
purple/blue wallpaper (with a giant glass A), rounded light windows, a black
Mac-style cursor, an application taskbar and a searchable Start menu. It supports keyboard and mouse input, FAT12, FAT16 and FAT32
filesystems (Setup creates a FAT32 volume on big disks), Files, the Write document app, Terminal, ADisk (disks and partitions), System Health, AOS
Update and the AOS Setup installer. Installed AOS signs in on a Welcome screen
with the account the OOBE created, which is the device's administrator. There is no program format: the `.AIS` type was removed and program support is being redesigned.

AOS boots to a black screen with the AOS emblem (a white A with a blue
lightning bolt) fading in above a Windows 11 style spinner of white dots. The
desktop starts empty, over a wallpaper of glowing silk strands on an
indigo-to-blue gradient with a giant translucent A. **AOS Setup** (Start → Install AOS,
in the live ISO) is a full-screen installer on frosted glass that partitions a blank
disk and installs AOS onto it. Shut Down shows a Shutting down screen and powers the
machine off through ACPI. An installed AOS starts with only its basic
drivers; its first boot runs the **OOBE**, which installs the rest
("Getting devices ready"), asks for your region, a device name and your name,
checks for updates and greets you before the desktop. **AOS Update** checks
this repository for a newer preview build and installs it without rebuilding
the ISO; its **Test update** button installs a test update, boots it on the
next restart and then removes it again.

AOS is a preview: there are no releases, only numbered preview builds
("Preview build 1").

[Boot logo](docs/aos-boot.png) · [AOS Setup](docs/aos-setup.png) · [OOBE](docs/aos-oobe.png) · [Sign-in](docs/aos-signin.png) · [AOS Update](docs/aos-update.png)

![AOS desktop](docs/aos-desktop.png)

The Start menu and taskbar use AOS's light, rounded design. Open Start with
the AOS button, the Windows key or Ctrl+Esc; search for an app or launch one
of the pinned apps. [View the Start menu](docs/aos-start-menu.png).

This is the sole AOS edition in this repository. The former 16-bit BIOS source,
assembler, applications and build path have been removed. The current build
generates a bootable UEFI ISO with a native FAT12 data seed; an installed-disk
mode provides persistent saves. The live ISO keeps saves in RAM until shutdown.

Build and run from the repository root:

```text
rustup target add x86_64-unknown-none x86_64-unknown-uefi
python -m pip install -r aos/requirements-iso.txt
python aos/build.py
python aos/test.py
python aos/test_iso.py
python aos/test_setup.py
python aos/test_update.py
python aos/run.py
```

The build produces `aos/out/aos.iso`. See
[BUILDING.md](BUILDING.md) for run modes, [the architecture notes](docs/ARCHITECTURE.md)
for implementation details.

AOS is tested in QEMU with EDK2 firmware. Real hardware is untested. Its
desktop still uses a software renderer, and its application ABI is small and
experimental. AOS has no network stack: AOS Update reaches GitHub through a
host-side bridge on the second serial port, which `run.py` starts.

The code is distributed under the terms in [LICENSE](LICENSE).
