//! QEMU's USB tablet on a UHCI host controller: the absolute pointer.
//!
//! QEMU switches its window into absolute-pointer mode when a guest device
//! asks for it. With the VMware-style vmmouse that switch runs on the CPU
//! thread, which can deadlock QEMU's window on Windows while the host mouse
//! moves. A USB tablet is activated by the UHCI frame timer on QEMU's main
//! thread instead, so AOS prefers it and only falls back to vmmouse.
//!
//! The driver is deliberately small: one controller, one root port, one
//! device that must identify itself as QEMU's tablet (0627:0001), polled
//! through a single queue head.

use super::*;
use core::ptr::read_volatile;
use core::sync::atomic::{AtomicU16, AtomicU32};

const QEMU_VENDOR: u16 = 0x0627;
const QEMU_TABLET: u16 = 0x0001;

// UHCI registers (I/O space).
const USBCMD: u16 = 0x00;
const USBSTS: u16 = 0x02;
const USBINTR: u16 = 0x04;
const FRNUM: u16 = 0x06;
const FRBASEADD: u16 = 0x08;
const PORTSC: [u16; 2] = [0x10, 0x12];

// Transfer descriptor fields.
const TD_ACTIVE: u32 = 1 << 23;
const TD_ERRORS: u32 = 0x7e << 16;          // stalled, buffer, babble, NAK, CRC/timeout, bitstuff
const TD_THREE_TRIES: u32 = 3 << 27;
const PID_SETUP: u32 = 0x2d;
const PID_IN: u32 = 0x69;
const PID_OUT: u32 = 0xe1;
const TERMINATE: u32 = 1;
const QUEUE: u32 = 2;
const DEPTH_FIRST: u32 = 4;

// Layout of the controller's 4 KiB working page (after the frame list page).
const QH: usize = 0x000;
const TDS: usize = 0x040;                   // control transfer descriptors, 32 bytes apart
const MAX_TDS: usize = 8;
const SETUP: usize = 0x200;
const DATA: usize = 0x240;
const REPORT_TD: usize = 0x300;
const REPORT: usize = 0x340;

static BASE: AtomicU16 = AtomicU16::new(0);
static PAGE: AtomicU32 = AtomicU32::new(0);
static TOGGLE: AtomicU32 = AtomicU32::new(0);

fn outl(port: u16, value: u32) {
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") value) }
}

fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe { asm!("in eax, dx", in("dx") port, out("eax") value) }
    value
}

fn pci_address(device: u32, function: u32, offset: u32) -> u32 {
    0x8000_0000 | device << 11 | function << 8 | (offset & 0xfc)
}

fn pci_read(device: u32, function: u32, offset: u32) -> u32 {
    outl(0xcf8, pci_address(device, function, offset));
    inl(0xcfc)
}

fn pci_write(device: u32, function: u32, offset: u32, value: u32) {
    outl(0xcf8, pci_address(device, function, offset));
    outl(0xcfc, value);
}

fn wait_ticks(ticks: u64) {
    let start = TICKS.load(Ordering::Relaxed);
    while TICKS.load(Ordering::Relaxed).wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

fn read32(offset: usize) -> u32 {
    let page = PAGE.load(Ordering::Relaxed) as usize;
    unsafe { read_volatile((page + offset) as *const u32) }
}

fn write32(offset: usize, value: u32) {
    let page = PAGE.load(Ordering::Relaxed) as usize;
    unsafe { write_volatile((page + offset) as *mut u32, value) }
}

fn physical(offset: usize) -> u32 {
    PAGE.load(Ordering::Relaxed) + offset as u32
}

fn token(pid: u32, address: u32, endpoint: u32, toggle: u32, length: usize) -> u32 {
    let max_length = if length == 0 { 0x7ff } else { (length as u32 - 1) & 0x7ff };
    max_length << 21 | toggle << 19 | endpoint << 15 | address << 8 | pid
}

fn write_td(at: usize, link: u32, token: u32, buffer: u32) {
    write32(at, link);
    write32(at + 4, TD_THREE_TRIES | TD_ACTIVE);
    write32(at + 8, token);
    write32(at + 12, buffer);
}

/// One control transfer to endpoint 0; returns the bytes read in the data stage.
fn control(address: u32, setup: [u8; 8], read: usize, packet: usize) -> Option<usize> {
    for (i, byte) in setup.iter().enumerate() {
        let page = PAGE.load(Ordering::Relaxed) as usize;
        unsafe { write_volatile((page + SETUP + i) as *mut u8, *byte) };
    }
    let data_packets = read.div_ceil(packet);
    if data_packets + 2 > MAX_TDS { return None; }
    let td = |i: usize| TDS + i * 32;
    let mut count = 0;
    write_td(td(0), 0, token(PID_SETUP, address, 0, 0, 8), physical(SETUP));
    count += 1;
    for i in 0..data_packets {
        let length = packet.min(read - i * packet);
        write_td(td(count), 0, token(PID_IN, address, 0, (i as u32 + 1) & 1, length),
                 physical(DATA + i * packet));
        count += 1;
    }
    // Status stage: the opposite direction, always DATA1.
    let status_pid = if read > 0 { PID_OUT } else { PID_IN };
    write_td(td(count), TERMINATE, token(status_pid, address, 0, 1, 0), 0);
    count += 1;
    for i in 0..count - 1 {
        write32(td(i), physical(td(i + 1)) | DEPTH_FIRST);
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    write32(QH + 4, physical(td(0)));
    let start = TICKS.load(Ordering::Relaxed);
    let result = loop {
        let failed = (0..count).any(|i| read32(td(i) + 4) & (TD_ERRORS & !(1 << 19)) != 0
                                       && read32(td(i) + 4) & TD_ACTIVE == 0);
        if failed { break None; }
        if read32(td(count - 1) + 4) & TD_ACTIVE == 0 {
            let received = (1..=data_packets)
                .map(|i| ((read32(td(i) + 4) + 1) & 0x7ff) as usize)
                .sum();
            break Some(received);
        }
        if TICKS.load(Ordering::Relaxed).wrapping_sub(start) > 50 { break None; }
        core::hint::spin_loop();
    };
    write32(QH + 4, TERMINATE);
    wait_ticks(1);
    result
}

fn find_controller() -> Option<(u32, u32)> {
    for device in 0..32 {
        for function in 0..8 {
            let id = pci_read(device, function, 0);
            if id & 0xffff == 0xffff { continue; }
            // Class 0x0c (serial bus), subclass 0x03 (USB), interface 0x00 (UHCI).
            if pci_read(device, function, 8) >> 8 == 0x0c_03_00 { return Some((device, function)); }
        }
    }
    None
}

fn reset_port(base: u16, port: u16) -> bool {
    outw(base + port, 0x0200);              // port reset
    wait_ticks(6);
    outw(base + port, 0);
    wait_ticks(1);
    for _ in 0..10 {
        outw(base + port, 0x0004 | 0x000a); // enable, clear change bits
        wait_ticks(1);
        if inw(base + port) & 0x0004 != 0 { return true; }
    }
    false
}

/// Finds QEMU's USB tablet and starts polling it. `frame_list` and `page`
/// are two zeroed 4 KiB pages below 4 GiB.
pub(crate) fn enable(frame_list: u64, page: u64) -> bool {
    if frame_list == 0 || page == 0 || frame_list >= 1 << 32 || page >= 1 << 32 { return false; }
    let Some((device, function)) = find_controller() else { return false };
    let bar = pci_read(device, function, 0x20);
    if bar & 1 == 0 { return false; }
    let base = (bar & 0xffe0) as u16;
    let command = pci_read(device, function, 4);
    pci_write(device, function, 4, (command & 0xffff) | 0x5);    // I/O space, bus master
    pci_write(device, function, 0xc0, 0x8f00);                      // no legacy keyboard emulation
    PAGE.store(page as u32, Ordering::Relaxed);
    outw(base + USBCMD, 0x0004);                                    // global reset
    wait_ticks(2);
    outw(base + USBCMD, 0);
    outw(base + USBCMD, 0x0002);                                    // controller reset
    for _ in 0..100 {
        if inw(base + USBCMD) & 0x0002 == 0 { break; }
        wait_ticks(1);
    }
    write32(QH, TERMINATE);
    write32(QH + 4, TERMINATE);
    for frame in 0..1024 {
        unsafe { write_volatile((frame_list as *mut u32).add(frame), physical(QH) | QUEUE) };
    }
    outw(base + USBINTR, 0);
    outw(base + FRNUM, 0);
    outl(base + FRBASEADD, frame_list as u32);
    outw(base + USBSTS, 0xffff);
    outw(base + USBCMD, 0x0081);                                    // run, 64-byte packets
    // The tablet may share the root hub with another device (the --folder
    // boot's USB stick): take the first port whose device is QEMU's tablet.
    let tablet_port = PORTSC.iter().copied().find(|&port| {
        if inw(base + port) & 1 == 0 || !reset_port(base, port) { return false; }
        let descriptor = control(0, [0x80, 6, 0, 1, 0, 0, 18, 0], 18, 8);
        let page = PAGE.load(Ordering::Relaxed) as usize;
        let byte = |i: usize| unsafe { read_volatile((page + DATA + i) as *const u8) };
        let tablet = descriptor == Some(18)
            && u16::from_le_bytes([byte(8), byte(9)]) == QEMU_VENDOR
            && u16::from_le_bytes([byte(10), byte(11)]) == QEMU_TABLET;
        if !tablet { outw(base + port, 0); }                       // disable the port again
        tablet
    });
    let found = tablet_port.is_some()
        && control(0, [0x00, 5, 1, 0, 0, 0, 0, 0], 0, 8).is_some()
        && { wait_ticks(1); control(1, [0x00, 9, 1, 0, 0, 0, 0, 0], 0, 8).is_some() };
    if !found {
        outw(base + USBCMD, 0);
        return false;
    }
    BASE.store(base, Ordering::Relaxed);
    TOGGLE.store(0, Ordering::Relaxed);
    arm();
    true
}

pub(crate) fn active() -> bool {
    BASE.load(Ordering::Relaxed) != 0
}

fn arm() {
    let toggle = TOGGLE.load(Ordering::Relaxed);
    write_td(REPORT_TD, TERMINATE, token(PID_IN, 1, 1, toggle, 8), physical(REPORT));
    core::sync::atomic::fence(Ordering::SeqCst);
    write32(QH + 4, physical(REPORT_TD));
}

/// True when the tablet has delivered a report that `report` will return.
pub(crate) fn pending() -> bool {
    active() && read32(REPORT_TD + 4) & TD_ACTIVE == 0
}

/// The latest report: (left button, x, y) with x and y in 0..=0x7fff.
pub(crate) fn report() -> Option<(bool, u32, u32)> {
    if !pending() { return None; }
    let status = read32(REPORT_TD + 4);
    let received = ((status + 1) & 0x7ff) as usize;
    let result = if status & TD_ERRORS == 0 && received >= 5 {
        TOGGLE.fetch_xor(1, Ordering::Relaxed);
        let page = PAGE.load(Ordering::Relaxed) as usize;
        let byte = |i: usize| unsafe { read_volatile((page + REPORT + i) as *const u8) };
        Some((byte(0) & 1 != 0,
              u16::from_le_bytes([byte(1), byte(2)]) as u32,
              u16::from_le_bytes([byte(3), byte(4)]) as u32))
    } else { None };
    arm();
    result
}
