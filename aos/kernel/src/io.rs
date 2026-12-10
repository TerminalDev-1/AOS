//! Port I/O, PS/2 controller access and the debug serial port.

use super::*;

pub(crate) fn outb(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value) }
}

pub(crate) fn ps2_write(port: u16, value: u8) -> bool {
    for _ in 0..100_000 {
        if inb(0x64) & 2 == 0 {
            outb(port, value);
            return true;
        }
    }
    false
}

pub(crate) fn ps2_enable_mouse() -> bool {
    for _ in 0..32 {
        if inb(0x64) & 1 == 0 { break; }
        let _ = inb(0x60);
    }
    if !ps2_write(0x64, 0xa8) { return false; }
    if !ps2_write(0x64, 0xd4) || !ps2_write(0x60, 0xf4) { return false; }
    for _ in 0..100_000 {
        let status = inb(0x64);
        if status & 1 == 0 { continue; }
        let byte = inb(0x60);
        if status & 0x20 != 0 { return byte == 0xfa; }
    }
    false
}

pub(crate) fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe { asm!("in al, dx", in("dx") port, out("al") value) }
    value
}

pub(crate) fn serial_init() {
    outb(0x3f9, 0x00);
    outb(0x3fb, 0x80);
    outb(0x3f8, 0x03);
    outb(0x3f9, 0x00);
    outb(0x3fb, 0x03);
    outb(0x3fa, 0xc7);
    outb(0x3fc, 0x0b);
}

pub(crate) fn serial_write(bytes: &[u8]) {
    for &byte in bytes {
        while inb(0x3fd) & 0x20 == 0 {}
        outb(0x3f8, byte);
    }
}

pub(crate) fn serial_hex(mut value: u64) {
    let mut text = [b'0'; 16];
    for digit in text.iter_mut().rev() {
        let nibble = (value & 0xf) as u8;
        *digit = if nibble < 10 { b'0' + nibble } else { b'A' + nibble - 10 };
        value >>= 4;
    }
    serial_write(&text);
}
