# AOS repository notes

This repository contains one operating system: **AOS**, a 64-bit x86-64 UEFI
system. The former 16-bit BIOS edition has been removed. Do not describe the
current system as DOS or claim that it runs old 8086 binaries.

The source lives in `aos/`. The UEFI loader embeds a native FAT12 seed, exits
boot services and starts the freestanding Rust kernel. The kernel draws its
desktop to the UEFI graphics framebuffer, handles timer, keyboard and mouse
input, and offers Files (a file browser: path, New folder, Delete), Write, Terminal, ADisk,
System Health, Update and
(in the live ISO) the full-screen AOS Setup installer, followed on the first
boot of an installed disk by a full-screen OOBE that installs the drivers
beyond the basic set and asks for region, device name and user; later boots
open on a Welcome sign-in screen for that administrator account. The loader shows the AOS
emblem with a white spinner and boots a newer `KERNEL.ELF` installed by
AOS Update from the data volume (boot protocol version 5 also carries the ACPI RSDP, which
Shut Down uses to power off; the taskbar clock shows the OOBE region's local time, the
hardware clock being read as UTC); updates come from `updates/` in this
repository through the host bridge in `aos/bridge.py`. The `.AIS` file type was removed on 2026-12-11 (no format, no seed file, no
launching); the ring-3 scaffolding in `user.rs` is kept but unreachable until
programs are redesigned.
A kernel started from installation media (USB stick or disc, detected by the
loader from its device path) runs live from RAM and refuses raw disk writes
unless AOS Setup is installing, so the internal disk is only changed by Install AOS. The automated tests run in QEMU
with EDK2. On 2026-12-11 the owner booted the live USB on a Lenovo ThinkPad
E555 (AMD, UEFI BIOS HTET55WW 1.27), installed AOS with Setup onto its SATA
SSD over AHCI and booted the installed system from that SSD; that is the
only real hardware AOS has run on so far.

## Required build workflow

1. **Every AOS build must generate a fresh ISO.** From the repository root,
   run `python aos/build.py`. This creates the FAT12 seed, compiles the kernel
   and UEFI loader, and writes `aos/out/aos.iso`. A direct `cargo build` checks
   only a component and does not finish a system build.
2. Run `python aos/test.py`, `python aos/test_iso.py`, `python aos/test_setup.py`
   and `python aos/test_update.py` before calling a build working. The first
   boots an installed disk in QEMU; the second boots the ISO without a writable
   disk and checks the live RAM volume, taskbar, Start menu, window controls,
   cursor and the emblem boot screen; the third installs AOS onto a blank SATA disk on a
   q35 (AHCI) machine with AOS Setup, walks the first-boot OOBE
   (driver install, profile), signs in, and updates the installed disk's
   kernel and boot loader with AOS Update; the fourth runs Test update (install, reboot into it,
   removal) and delivers a newer kernel with AOS Update. AOS ships preview
   builds only, no releases: to publish one, bump the preview build number in
   `aos/kernel/src/update.rs`, build, run `python aos/publish_update.py` and
   commit `updates/`.
3. Use `python aos/run.py` to boot the ISO interactively (the COM2 bridge for
   Update always runs). Add `--installed` for persistent disk data,
   `--with-disk` to give AOS Setup a blank disk, or `--boot-disk` to boot the
   disk Setup installed. `run.py` sets the guest resolution to fit the host
   screen (`--resolution WxH` overrides it). Update the docs when behavior
   changes.

AOS is an independently developed operating system with its own architecture,
identity and development direction. The owner has authorized breaking changes
as needed for its development. Keep claims tied to source or tests. Do not push
to any published repository without a request.

The public AOS repository is `TerminalDev-1/AOS`, with `origin` as its only
Git remote. Keep development and publishing focused on the AOS project.
The Desktop workspace is `C:\Users\gamer\Desktop\AOS`, with this repository
inside `C:\Users\gamer\Desktop\AOS\AOS`.

The current direction is to keep Rust and AOS's own visual identity: a smooth
purple/blue wallpaper, rounded light windows, an AOS-branded Start menu and a
light bottom taskbar. Do not replace this with Windows wallpaper or branding.
The owner's language-choice clarification is
recorded in `How-developer-felt-when-he-discovered-that-operating-systems-could-be-built-in-other-languages-not-mainly-assembly.md`.

## Known issues (fix next session)

- **System Health memory shows "0% in use".** The Memory card and the health
  check read 0% even though AOS plainly uses memory (the card's MB figure and
  the real footprint disagree with it). The percentage calculation is wrong
  somewhere between the used and total figures in `render_system_health`; find
  it and make the percent, the bar and the "Memory" health row agree.

## Milestones

- **2026-12-11, AOS Beta 1.** After a month away the owner came back to AOS and,
  in a single day, it went from a QEMU toy to a system that runs on real
  hardware (Lenovo ThinkPad E555): installed from a USB stick onto the SSD over
  AHCI, booted with its own loader, signed in, cooled the CPU with AMD P-state
  control, shut the machine off through ACPI, and does it all in about 21.7 MB.
  Along the way: a FAT32 data volume that fills the disk, a glass Setup, an OOBE
  with a Welcome sign-in, ADisk, a file browser, a black Mac-style cursor, a
  wallpaper with a giant glass A and a terminal. The owner's verdict after
  installing it: it works flawlessly, and it was a wild ride to get there. This
  is the point the project stopped being an experiment and became a real OS.
