# Building and running AOS

Install Rust, Python 3.10 or newer, QEMU x86-64 with EDK2 firmware, and the
Python requirements:

```text
rustup target add x86_64-unknown-none x86_64-unknown-uefi
python -m pip install -r aos/requirements-iso.txt
```

From the repository root, build and test:

```text
python aos/build.py
python aos/test.py
python aos/test_iso.py
python aos/test_setup.py
python aos/test_update.py
```

Every full build creates a fresh `aos/out/aos.iso`. The build generates its
FAT12 data volume directly, compiles the kernel and UEFI loader, and packages
the loader and seed in a UEFI El Torito ISO. The build does not use 16-bit
source or a BIOS disk image.

Boot the live ISO in QEMU with `python aos/run.py`. The launcher always runs
the host bridge (`aos/bridge.py`) on the guest's second serial port, which
serves AOS Update. Live saves go to a RAM-backed data volume and
disappear on shutdown. Use `python aos/run.py --installed` for a combined
EFI/data disk with persistent files. `python aos/install.py` refreshes that image while preserving
its data partition. `python aos/run.py --folder` retains a virtual EFI folder
path for development, and `--skip-build` uses existing binaries.

## AOS Setup

`python aos/run.py --with-disk` boots the live ISO with a blank 64 MB disk,
`aos/out/target-disk.img`, attached. Open Start and choose **Install AOS**
(or search "setup"); Setup opens straight away, without restarting.
Setup is full-screen and modelled
on Windows Setup:
language, Install now, license terms (Space ticks the box), drive selection,
then "Installing AOS" with five steps and a restart countdown. It writes an
MBR, a FAT16 EFI partition holding the loader and the FAT12 data volume,
writing the partition table last. Boot the result on its own with
`python aos/run.py --boot-disk`. Install AOS only appears in a live session.

## First-boot OOBE

Setup marks the installed disk (`AOSOOBE1` in the MBR boot-code area, which
UEFI does not use). On its first boot AOS starts with its basic drivers only
and runs a full-screen out-of-box experience. It begins with "Getting devices
ready", which installs the other drivers, then asks for the country or region
(Up/Down, Enter), device name (default
`AOS-PC`), the user's name (required), an update check through the bridge,
then "Hi, <name>" and "We're getting things ready for you". The answers are
saved to `SETTINGS.CFG` on the data volume and the marker is cleared. The name
appears in the Start menu, the terminal prompt becomes `name@device`
(`whoami`, `neofetch`), and System Health shows the device name.

## Accounts and sign-in

The account the OOBE creates is the device's **administrator**
(`role=administrator` in `SETTINGS.CFG`; a `role=standard` account is a
standard user). Every later boot of the installed disk opens on a Welcome
sign-in screen: the account picture, name and role over the dimmed wallpaper,
with the account already chosen, so Sign in (or Enter) signs in, shows
"Welcome" and opens the desktop. Only an administrator can install updates or
run Test update. The Start menu shows the account and its role;
`groups` in Terminal prints `administrators users` for an administrator.

## Write

Write is the document app. Its toolbar has New, Open and Save (also Ctrl+N,
Ctrl+O and Ctrl+S) and shows whether the document is saved or edited. The
document sits on a white page with word wrap, scrolls to follow the caret,
shows lines that start with `# ` as headings, and has a status bar with the
word and character count and the caret's line and column. Documents are plain
text in `DOCUMENT.TXT`.

## Drivers

The kernel always carries its basic drivers: the GOP display, PS/2 keyboard,
PIT timer, ATA disk and FAT12. The others are installed on first setup only:
PS/2 mouse, QEMU absolute pointer, CMOS real-time clock and the AOS bridge
(COM2, used by Update). During "Getting devices ready" AOS probes
for each device, starts its driver if the device is there (a missing device is
skipped and logged), and records the installed drivers in `DRIVERS.CFG`.
Later boots start only the drivers listed there. Until the mouse driver is
installed there is no pointer, and without the clock driver the taskbar shows
no time. The live ISO, like any image without `DRIVERS.CFG`, carries every
driver, as an installer environment.

## AOS Update

Start → **Update** checks for a newer preview build. AOS has no releases:
the version is a preview build number, `preview-NNNN` internally and
"Preview build N" on screen. AOS has no network stack, so the
host bridge (`aos/bridge.py`) fetches `updates/manifest.json` and the files
it lists from `TerminalDev-1/AOS` on GitHub, verifies their SHA-256, and
streams them over COM2. AOS writes them to the data volume; after a restart
the loader boots `KERNEL.ELF` from that volume when its preview build is newer
than the kernel built into the loader. To publish a new preview, bump the
build number in `AOS_VERSION_MARKER` (`aos/kernel/src/update.rs`), run
`python aos/build.py` and `python aos/publish_update.py`, then commit and push
`updates/`. Set
`AOS_UPDATE_SOURCE` to a folder or URL to test against another feed. Updates
installed in a live session are lost on restart; install AOS to keep them.

A release also carries the boot loader, `BOOTX64.EFI`, listed in the
manifest apart from the files (kernels that predate loader updates never
download it). When an updated kernel starts under an older loader (the
loader's build is the version of the kernel embedded in it), it finishes the
update before sign-in with a full-screen "Working on updates": it streams the
new loader from the bridge into free clusters of the EFI partition AOS Setup
created, writes its FAT chain, switches the `BOOTX64.EFI` directory entry in
one sector write and frees the old copy last, so a power cut leaves one
complete loader. The next boot runs the new loader. Disks not made by AOS
Setup keep their loader.

**Test update** (or T in the Update window) runs a real update without
changing the version. It downloads the published kernel through the bridge
(which verifies the SHA-256) and installs it as a one-off test update,
`TESTKERN.ELF`, next to any real update. On the next restart the loader boots
the test update whatever its build number, and AOS removes it as soon as it
is running, then opens Update with the result. The restart after that runs the
normal AOS again. A real `KERNEL.ELF` is never touched. The test needs an
installed AOS, because the live session forgets files on restart.

## Display resolution

`python aos/run.py` picks the largest standard mode that fits the host's
screen (for example 1680x1050 on a 1920x1200 display), passes it to the loader
through the QEMU `fw_cfg` entry `opt/aos/resolution`, and turns off GTK
zoom-to-fit so every guest pixel maps to one screen pixel. Override it with
`--resolution WxH`. Without the entry the firmware default (1280x800) is used,
as in the tests.

## Booting on a PC

AOS's automated tests run in QEMU; it has also been installed and booted on
a ThinkPad E555 (AMD, SATA SSD over AHCI). To try it on a real UEFI PC, copy
`aos/out/esp/EFI/BOOT/BOOTX64.EFI` to `\EFI\BOOT\BOOTX64.EFI` on a FAT32 USB
stick (the loader carries the kernel and the live data volume), turn Secure
Boot off, and pick the stick's UEFI entry in the firmware boot menu. It runs
live from RAM. If the loader cannot start AOS, it stops with the reason on
screen instead of returning to the firmware, which would boot the next entry.
The loader keeps everything it hands the kernel below 4 GiB, because the
kernel maps only the first 4 GiB.

Outside QEMU the loader switches to the display's native resolution: the
preferred timing in the EDID the firmware read from the panel, or the
largest mode the firmware offers when there is no EDID. (QEMU's firmware
publishes no EDID, so it keeps the size `run.py` requests. QEMU's standard
VGA also rounds a 1366-pixel width to 1360 while its firmware still writes
1366-pixel rows, so 1366x768 looks skewed in QEMU only.) AOS drives the first
SATA disk through an AHCI controller (`kernel/src/ahci.rs`), the mode most PCs
run SATA in, and falls back to the legacy IDE interface when there is none.
NVMe drives are not supported yet: Setup reports "We couldn't find any drives".

## Desktop

The taskbar is centred: Start, then Files, Write, Terminal, ADisk and System
Health; Start opens centred above it. Start has the only search box; type as soon as it opens (a caret
blinks in the box). Drag a window by its title bar to move it; it stays on
screen between the top bar and the taskbar.

**The data volume.** AOS Setup formats the rest of the disk as one volume
(partition type 0x01, volume `AOS (C:)`) and copies the starter files from the
seed image into it. Up to 2 GB it is FAT16, with the cluster size scaled to the
space (4 KiB to 32 KiB, 65524 clusters at most). A bigger disk gets FAT32 that
fills the whole disk, with 4 KiB clusters up to 8 GB and then 8, 16 and 32 KiB
(FSInfo keeps the free-cluster count, so System Health and Files do not read the
whole FAT). The live session still uses the 1.44 MB FAT12 seed in RAM. The kernel
reads FAT12, FAT16 and FAT32, so installs made by earlier previews keep working
(their volume stays as it was until reinstalled). `test_setup.py` installs onto
a 64 MB disk (FAT16); `AOS_SETUP_DISK_MB=4096` installs onto 4 GB (FAT32), and
`AOS_WAIT_SCALE` stretches its waits when QEMU on Windows delivers few timer
ticks.

**Files** is a file browser. Its navigation pane lists Home, the folders in it and
This PC: the AOS drive (`AOS (C:)`, or `AOS Live (RAM)` in the live session) with a
bar and its free and total space. The toolbar has Back, a path
(`Home / DOCS / ...`), **+ New folder** (Ctrl+N) and **Delete** (the Delete key:
press it twice, the first press asks; only empty folders can be deleted). The list
shows name, type and size, and a status bar shows the item count and the selected
item. Text files open in a viewer.

**System Health** shows, refreshed every second: processor load (the share of
time AOS was not halted waiting for input), memory in use (what the loader
holds plus the pages the kernel allocated), the volume's free space, the
disk's model and size, and checks for the disk, volume, free space (10% or
more), memory (under 90% in use), clock and pointer driver, with the uptime.

## Power use

When there is nothing to do, the kernel halts the CPU (`hlt`) until the next
timer interrupt. The PIT runs at 1000 Hz, so a halted CPU wakes within a
millisecond to poll the keyboard, the PS/2 mouse and the USB tablet; the
system tick (`TICKS`) still counts 100 per second. Only the timer line (IRQ0)
of the legacy PIC is unmasked, which is the setup that is proven on the
ThinkPad; the other lines have a harmless handler in case one fires
spuriously. Before this the desktop loop spun one core at 100% all the time.

On AMD family 15h processors (the ThinkPad E555) the kernel also holds the
lowest hardware P-state (lowest clock and voltage) while the load is under 20%
and returns to the fastest one at 50% or more (`power.rs`, MSRs C0010061-63);
System Health shows the processor temperature from the northbridge sensor and
the current state. Both are skipped when the processor is not AMD family 15h
with hardware P-states, so QEMU is unaffected and this is only verifiable on
real hardware.

## Input

The QEMU launcher enables an absolute pointer: the AOS cursor follows the
Windows pointer when it enters the guest display, without clicking to capture
the mouse. The pointer is QEMU's USB tablet, which `run.py` attaches
(`-usb -device usb-tablet`) and AOS drives through a small UHCI driver
(`kernel/src/usbtablet.rs`). AOS falls back to QEMU's VMware-style vmmouse when
there is no tablet, but avoid relying on it on Windows hosts: vmmouse asks
QEMU for absolute mode from the CPU thread, and QEMU's window can deadlock if
the host mouse moves at that moment (reproducible every time with
`-display sdl`). The tablet's switch runs on QEMU's main thread. PS/2 relative
input remains available when no absolute pointer is present. In a manually captured QEMU window, Ctrl+Alt+G releases input.

On systems with nonstandard locations, set `QEMU_X64`, `AOS_UEFI_CODE` and
`AOS_UEFI_VARS`. These are paths to QEMU and its EDK2 code and variable images.

The full-width bottom taskbar contains a Start button, app search, pinned
application buttons and an RTC clock/date. Use the Windows key, Ctrl+Esc,
the Start button or the search field to open Start. Type an application name
to filter the list, use Up/Down and Enter to launch it, or click an app or
one of the six pinned tiles. Esc or an outside click dismisses Start. Its
Power entry opens a menu with Shut Down and Restart. The top bar shows the AOS
wordmark, the active app and the keyboard shortcuts. The shell keeps AOS's
rounded light panels and smooth purple/blue wallpaper. Start uses a black A emblem
with electric blue lightning and a matching emblem in the menu header.

Use Left/Right to select a taskbar app and Enter to open it. Clicking its
active taskbar button minimizes the window; clicking again restores it.
Files uses Up/Down. Esc goes up a folder. Files browses every folder of the volume. Terminal currently supports `help`, `dir`, `type NAME`,
`ver` and `mem`. ADisk lists the disk, its partitions, the unallocated space
and the AOS volume's used and free space (it only reads the partition table).

The install media (USB stick or disc) is install-only: it always runs live
from RAM, even when the computer's disk already holds AOS, and the kernel
refuses raw disk writes until AOS Setup runs. The disk changes only when you
open Install AOS and finish Setup.

Window title bars have minimize, maximize/restore and close buttons at the
right. Maximize fills the workspace between the AOS header and taskbar. Minimize
and close hide the app window; click its taskbar button or select it and press
Enter to reopen it. Editor buffers stay in memory. The UEFI splash displays
a large red AOS logo across the screen before the kernel is loaded.
