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
the host bridge on the guest's second serial port, which serves the Store
catalogue and AOS Update. Live saves go to a RAM-backed data volume and
disappear on shutdown. Use `python aos/run.py --installed` for a combined
EFI/data disk with persistent files. `python aos/install.py` refreshes that image while preserving
its data partition. `python aos/run.py --folder` retains a virtual EFI folder
path for development, and `--skip-build` uses existing binaries.

## AOS Setup

`python aos/run.py --with-disk` boots the live ISO with a blank 64 MB disk,
`aos/out/target-disk.img`, attached. Open Start and choose **Install AOS**
(or search "setup"). Setup is full-screen and modelled on Windows Setup:
language, Install now, license terms (Space ticks the box), drive selection,
then "Installing AOS" with five steps and a restart countdown. It writes an
MBR, a FAT16 EFI partition holding the loader and the FAT12 data volume,
writing the partition table last. Boot the result on its own with
`python aos/run.py --boot-disk`. Install AOS only appears in a live session.

## First-boot OOBE

Setup marks the installed disk (`AOSOOBE1` in the MBR boot-code area, which
UEFI does not use). On its first boot AOS runs a full-screen out-of-box
experience: country or region (Up/Down, Enter), device name (default
`AOS-PC`), the user's name (required), an update check through the bridge,
then "Hi, <name>" and "We're getting things ready for you". The answers are
saved to `SETTINGS.CFG` on the data volume and the marker is cleared. The name
appears in the Start menu, the terminal prompt becomes `name@device`
(`whoami`, `neofetch`), and System shows the device name and region.

## AOS Update

Start → **Update** checks for a newer AOS. AOS has no network stack, so the
host bridge (`aos/store.py`) fetches `updates/manifest.json` and the files
it lists from `TerminalDev-1/AOS` on GitHub, verifies their SHA-256, and
streams them over COM2. AOS writes them to the data volume; after a restart
the loader boots `KERNEL.ELF` from that volume when its version is newer than
the kernel built into the loader. To publish a release, bump `version` in
`aos/kernel/Cargo.toml`, run `python aos/build.py` and
`python aos/publish_update.py`, then commit and push `updates/`. Set
`AOS_UPDATE_SOURCE` to a folder or URL to test against another feed. Updates
installed in a live session are lost on restart; install AOS to keep them.

**Test update** (or T in the Update window) checks the whole path without
changing the system: it fetches the manifest, downloads every file through
the bridge (which verifies the SHA-256), writes a scratch copy to the data
volume, reads it back, compares it byte for byte and deletes it. The version
stays as it is.

## Display resolution

`python aos/run.py` picks the largest standard mode that fits the host's
screen (for example 1680x1050 on a 1920x1200 display), passes it to the loader
through the QEMU `fw_cfg` entry `opt/aos/resolution`, and turns off GTK
zoom-to-fit so every guest pixel maps to one screen pixel. Override it with
`--resolution WxH`. Without the entry the firmware default (1280x800) is used,
as in the tests.

## Input

The QEMU launcher enables an absolute pointer: the AOS cursor follows the
Windows pointer when it enters the guest display, without clicking to capture
the mouse. PS/2 relative input remains available when the virtual pointer is
absent. In a manually captured QEMU window, Ctrl+Alt+G releases input.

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
Files and Programs
use Up/Down. Esc returns to Files. Files can browse the FAT12 root and the
example `DOCS` folder. Terminal currently supports `help`, `dir`, `type NAME`,
`ver` and `mem`. See [AIS programming](docs/AIS-PROGRAMMING.md) for the native
program format.

Window title bars have minimize, maximize/restore and close buttons at the
right. Maximize fills the workspace between the AOS header and taskbar. Minimize
and close hide the app window; click its taskbar button or select it and press
Enter to reopen it. Editor buffers stay in memory. The UEFI splash displays
a large red AOS logo across the screen before the kernel is loaded.
