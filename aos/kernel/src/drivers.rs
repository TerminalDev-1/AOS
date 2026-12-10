//! AOS drivers. The kernel always carries its basic drivers (GOP display,
//! PS/2 keyboard, PIT timer, ATA disk and FAT12), which it needs to boot.
//! The rest are installed on first setup, during the OOBE's "Getting devices
//! ready" phase: AOS probes for each device, starts its driver, and records
//! it in DRIVERS.CFG. Later boots start only the drivers listed there.

use super::*;

pub(crate) const PS2_MOUSE: u8 = 1;
pub(crate) const ABSOLUTE_POINTER: u8 = 2;
pub(crate) const BRIDGE: u8 = 4;
pub(crate) const CLOCK: u8 = 8;
const ALL: u8 = PS2_MOUSE | ABSOLUTE_POINTER | BRIDGE | CLOCK;

/// The installable drivers, in install order: bit, name shown during
/// setup, and the token written to DRIVERS.CFG.
pub(crate) const INSTALLABLE: [(u8, &str, &[u8]); 4] = [
    (PS2_MOUSE, "PS/2 mouse", b"ps2mouse"),
    (ABSOLUTE_POINTER, "QEMU absolute pointer", b"absolutepointer"),
    (CLOCK, "CMOS real-time clock", b"clock"),
    (BRIDGE, "AOS bridge (Store and Update)", b"bridge"),
];

static INSTALLED: AtomicU8 = AtomicU8::new(0);

pub(crate) fn installed(driver: u8) -> bool {
    INSTALLED.load(Ordering::Relaxed) & driver != 0
}

pub(crate) fn mark_installed(driver: u8) {
    INSTALLED.fetch_or(driver, Ordering::Relaxed);
}

/// Picks the drivers to start at boot. A disk waiting for its first-boot
/// setup starts with the basic drivers only; a set-up disk starts what
/// DRIVERS.CFG lists. The live ISO (like any image without DRIVERS.CFG)
/// carries every driver, as an installer environment.
pub(crate) fn load(disk: Option<RootInfo>, first_setup: bool) {
    let mut wanted = 0u8;
    if first_setup {
        serial_write(b"AOS drivers: basic drivers only until first setup\r\n");
    } else if let Some(file) = disk.and_then(|root| find_file(root, b"DRIVERS CFG").map(|f| (root, f))) {
        let mut text = [0u8; 256];
        let length = read_file(file.0, file.1, &mut text);
        for line in text[..length].split(|&b| b == b'\n') {
            if let Some((bit, _, _)) = INSTALLABLE.iter().find(|(_, _, token)| *token == line) {
                wanted |= *bit;
            }
        }
    } else {
        wanted = ALL;
    }
    INSTALLED.store(wanted, Ordering::Relaxed);
}

/// Records the installed drivers in DRIVERS.CFG.
pub(crate) fn save(root: RootInfo) -> bool {
    let mut text = [0u8; 256];
    let mut n = 0;
    for (bit, _, token) in INSTALLABLE {
        if installed(bit) {
            text[n..n + token.len()].copy_from_slice(token);
            n += token.len();
            text[n] = b'\n';
            n += 1;
        }
    }
    save_text(root, b"DRIVERS CFG", &text[..n])
}

/// The AOS bridge's UART: present when its scratch register holds a value.
pub(crate) fn bridge_present() -> bool {
    const PORT: u16 = 0x2f8;
    outb(PORT + 7, 0x5a);
    let first = inb(PORT + 7) == 0x5a;
    outb(PORT + 7, 0xa5);
    first && inb(PORT + 7) == 0xa5
}

/// The CMOS clock: present when its status register reads back sensibly.
pub(crate) fn clock_present() -> bool {
    outb(0x70, 0x0b);
    let mode = inb(0x71);
    mode != 0xff
}
