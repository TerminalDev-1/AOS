//! AHCI (SATA) disk driver: one-sector reads and writes on the first SATA
//! disk, by polling. Most PCs since about 2010 run their SATA controller in
//! AHCI mode, which hides the legacy IDE ports the IDE driver uses.
//!
//! One controller, one port (the first one with an ATA disk attached, so a
//! CD or DVD drive is skipped), one command slot, interrupts off. Commands
//! use 48-bit LBA, then FLUSH CACHE EXT after each write.

use super::*;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, AtomicU64};

// HBA (controller) registers.
const GHC: usize = 0x04;
const PI: usize = 0x0c;
const CAP2: usize = 0x24;
const BOHC: usize = 0x28;
const GHC_AE: u32 = 1 << 31;

// Port registers, at 0x100 + port * 0x80.
const P_CLB: usize = 0x00;
const P_CLBU: usize = 0x04;
const P_FB: usize = 0x08;
const P_FBU: usize = 0x0c;
const P_IS: usize = 0x10;
const P_IE: usize = 0x14;
const P_CMD: usize = 0x18;
const P_TFD: usize = 0x20;
const P_SIG: usize = 0x24;
const P_SSTS: usize = 0x28;
const P_SERR: usize = 0x30;
const P_CI: usize = 0x38;
const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const IS_TFES: u32 = 1 << 30;
const SIG_ATA: u32 = 0x0000_0101;

// ATA commands.
const IDENTIFY: u8 = 0xec;
const READ_DMA_EXT: u8 = 0x25;
const WRITE_DMA_EXT: u8 = 0x35;
const FLUSH_CACHE_EXT: u8 = 0xea;

// Layout of the driver's DMA page: command list (1 KiB aligned), received
// FIS area (256 B aligned) and one command table (128 B aligned).
const COMMAND_LIST: usize = 0x000;
const RECEIVED_FIS: usize = 0x400;
const COMMAND_TABLE: usize = 0x800;

static PORT: AtomicU64 = AtomicU64::new(0);          // MMIO address of the port registers
static DMA: AtomicU32 = AtomicU32::new(0);           // the command page
static BUFFER: AtomicU32 = AtomicU32::new(0);        // one-sector data page
static SECTORS: AtomicU32 = AtomicU32::new(0);

fn outl(port: u16, value: u32) {
    unsafe { asm!("out dx, eax", in("dx") port, in("eax") value) }
}

fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe { asm!("in eax, dx", in("dx") port, out("eax") value) }
    value
}

fn pci_read(device: u32, function: u32, offset: u32) -> u32 {
    outl(0xcf8, 0x8000_0000 | device << 11 | function << 8 | (offset & 0xfc));
    inl(0xcfc)
}

fn pci_write(device: u32, function: u32, offset: u32, value: u32) {
    outl(0xcf8, 0x8000_0000 | device << 11 | function << 8 | (offset & 0xfc));
    outl(0xcfc, value);
}

fn mmio_read(address: u64) -> u32 {
    unsafe { read_volatile(address as *const u32) }
}

fn mmio_write(address: u64, value: u32) {
    unsafe { write_volatile(address as *mut u32, value) }
}

fn port_read(register: usize) -> u32 {
    mmio_read(PORT.load(Ordering::Relaxed) + register as u64)
}

fn port_write(register: usize, value: u32) {
    mmio_write(PORT.load(Ordering::Relaxed) + register as u64, value)
}

fn dma_write32(offset: usize, value: u32) {
    let page = DMA.load(Ordering::Relaxed) as usize;
    unsafe { write_volatile((page + offset) as *mut u32, value) }
}

fn dma_write8(offset: usize, value: u8) {
    let page = DMA.load(Ordering::Relaxed) as usize;
    unsafe { write_volatile((page + offset) as *mut u8, value) }
}

/// Waits up to `ticks` timer ticks (about 10 ms each) for `done`.
fn wait(ticks: u64, done: impl Fn() -> bool) -> bool {
    let start = TICKS.load(Ordering::Relaxed);
    loop {
        if done() { return true; }
        if TICKS.load(Ordering::Relaxed).wrapping_sub(start) > ticks { return false; }
        core::hint::spin_loop();
    }
}

/// The kernel identity-maps memory with 2 MiB pages, cached below
/// 0xE0000000. Controller registers must not be cached: mark the 2 MiB
/// page holding them uncached.
fn uncache(address: u64) {
    let cr3: u64;
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)) };
    let table = |base: u64, index: u64| (base & 0x000f_ffff_ffff_f000) + index * 8;
    let pml4e = unsafe { read_volatile(table(cr3, (address >> 39) & 511) as *const u64) };
    if pml4e & 1 == 0 { return; }
    let pdpte = unsafe { read_volatile(table(pml4e, (address >> 30) & 511) as *const u64) };
    if pdpte & 1 == 0 || pdpte & 0x80 != 0 { return; }
    let entry = table(pdpte, (address >> 21) & 511) as *mut u64;
    unsafe {
        let pde = read_volatile(entry);
        if pde & 0x81 != 0x81 { return; }       // present 2 MiB page
        write_volatile(entry, pde | 0x18);       // PCD | PWT
        asm!("invlpg [{}]", in(reg) address, options(nostack, preserves_flags));
    }
}

fn find_controller() -> Option<(u32, u32)> {
    for device in 0..32 {
        for function in 0..8 {
            if pci_read(device, function, 0) & 0xffff == 0xffff { continue; }
            // Class 0x01 (storage), subclass 0x06 (SATA), interface 0x01 (AHCI).
            if pci_read(device, function, 8) >> 8 == 0x01_06_01 { return Some((device, function)); }
        }
    }
    None
}

fn stop_port() -> bool {
    port_write(P_CMD, port_read(P_CMD) & !CMD_ST);
    if !wait(50, || port_read(P_CMD) & CMD_CR == 0) { return false; }
    port_write(P_CMD, port_read(P_CMD) & !CMD_FRE);
    wait(50, || port_read(P_CMD) & CMD_FR == 0)
}

/// Runs one command on slot 0. `write` sends the buffer to the disk.
fn command(ata: u8, lba: u64, count: u16, bytes: u32, write: bool) -> bool {
    if PORT.load(Ordering::Relaxed) == 0 { return false; }
    let table = DMA.load(Ordering::Relaxed) as usize + COMMAND_TABLE;
    unsafe { write_bytes(table as *mut u8, 0, 0x80 + 16) };
    // Command header: a 5-dword host-to-device FIS, one PRDT entry.
    let flags = 5 | if write { 1 << 6 } else { 0 } | if bytes > 0 { 1 << 16 } else { 0 };
    dma_write32(COMMAND_LIST, flags);
    dma_write32(COMMAND_LIST + 4, 0);
    dma_write32(COMMAND_LIST + 8, table as u32);
    dma_write32(COMMAND_LIST + 12, 0);
    // Register host-to-device FIS.
    let fis = COMMAND_TABLE;
    let lba_bytes = lba.to_le_bytes();
    for (i, value) in [0x27, 0x80, ata, 0, lba_bytes[0], lba_bytes[1], lba_bytes[2], 0x40,
                       lba_bytes[3], lba_bytes[4], lba_bytes[5], 0,
                       count as u8, (count >> 8) as u8, 0, 0].into_iter().enumerate() {
        dma_write8(fis + i, value);
    }
    if bytes > 0 {
        dma_write32(COMMAND_TABLE + 0x80, BUFFER.load(Ordering::Relaxed));
        dma_write32(COMMAND_TABLE + 0x84, 0);
        dma_write32(COMMAND_TABLE + 0x8c, bytes - 1);
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    if !wait(100, || port_read(P_TFD) & 0x88 == 0) { return false; }   // not busy, no DRQ
    port_write(P_IS, !0);
    port_write(P_CI, 1);
    let finished = wait(300, || port_read(P_CI) & 1 == 0 || port_read(P_IS) & IS_TFES != 0);
    core::sync::atomic::fence(Ordering::SeqCst);
    finished && port_read(P_CI) & 1 == 0 && port_read(P_IS) & IS_TFES == 0
        && port_read(P_TFD) & 1 == 0
}

/// Finds the first SATA disk on an AHCI controller and readies it.
/// `command_page` and `buffer_page` are zeroed 4 KiB pages below 4 GiB.
pub(crate) fn enable(command_page: u64, buffer_page: u64) -> bool {
    if command_page == 0 || buffer_page == 0 || command_page >> 32 != 0 || buffer_page >> 32 != 0 {
        return false;
    }
    let Some((device, function)) = find_controller() else { return false };
    let bar = pci_read(device, function, 0x24);
    // A 64-bit BAR placed above 4 GiB is outside the kernel's identity map.
    if bar & 0x6 == 0x4 && pci_read(device, function, 0x28) != 0 {
        serial_write(b"AOS AHCI controller is above 4 GiB, not used\r\n");
        return false;
    }
    let abar = (bar & 0xffff_fff0) as u64;
    if abar == 0 { return false; }
    let pci_command = pci_read(device, function, 4);
    pci_write(device, function, 4, (pci_command & 0xffff) | 0x6);    // memory space, bus master
    uncache(abar);
    // Take the controller from the firmware if it still owns it.
    if mmio_read(abar + CAP2 as u64) & 1 != 0 {
        mmio_write(abar + BOHC as u64, mmio_read(abar + BOHC as u64) | 2);
        wait(30, || mmio_read(abar + BOHC as u64) & 1 == 0);
        wait(5, || mmio_read(abar + BOHC as u64) & 0x10 == 0);
    }
    mmio_write(abar + GHC as u64, mmio_read(abar + GHC as u64) | GHC_AE);
    mmio_write(abar + GHC as u64, mmio_read(abar + GHC as u64) & !2);   // interrupts off
    let ports = mmio_read(abar + PI as u64);
    DMA.store(command_page as u32, Ordering::Relaxed);
    BUFFER.store(buffer_page as u32, Ordering::Relaxed);
    for port in 0..32u64 {
        if ports & (1 << port) == 0 { continue; }
        let registers = abar + 0x100 + port * 0x80;
        let status = mmio_read(registers + P_SSTS as u64);
        // Device present with the link up, and an ATA disk (not ATAPI).
        if status & 0xf != 3 || mmio_read(registers + P_SIG as u64) != SIG_ATA { continue; }
        PORT.store(registers, Ordering::Relaxed);
        if !stop_port() { continue; }
        dma_write32(COMMAND_LIST, 0);
        port_write(P_CLB, command_page as u32 + COMMAND_LIST as u32);
        port_write(P_CLBU, 0);
        port_write(P_FB, command_page as u32 + RECEIVED_FIS as u32);
        port_write(P_FBU, 0);
        port_write(P_SERR, !0);
        port_write(P_IS, !0);
        port_write(P_IE, 0);
        port_write(P_CMD, port_read(P_CMD) | CMD_SUD | CMD_POD | CMD_FRE);
        port_write(P_CMD, port_read(P_CMD) | CMD_ST);
        if command(IDENTIFY, 0, 0, 512, false) {
            let words = buffer_page as *const u16;
            let word = |i: usize| unsafe { read_volatile(words.add(i)) } as u64;
            let lba48 = word(100) | word(101) << 16 | word(102) << 32 | word(103) << 48;
            let lba28 = word(60) | word(61) << 16;
            let sectors = if lba48 != 0 { lba48 } else { lba28 };
            if sectors != 0 {
                super::storage::remember_disk_model(&|index| word(index) as u16);
                SECTORS.store(sectors.min(u32::MAX as u64) as u32, Ordering::Relaxed);
                serial_write(b"AOS AHCI disk found on SATA port 0x");
                serial_hex(port);
                serial_write(b"\r\n");
                return true;
            }
        }
        stop_port();
    }
    PORT.store(0, Ordering::Relaxed);
    false
}

pub(crate) fn active() -> bool {
    SECTORS.load(Ordering::Relaxed) != 0
}

pub(crate) fn sectors() -> Option<u32> {
    active().then(|| SECTORS.load(Ordering::Relaxed))
}

pub(crate) fn read_sector(lba: u32, buffer: &mut [u8; 512]) -> bool {
    if !active() || lba >= SECTORS.load(Ordering::Relaxed) { return false; }
    if !command(READ_DMA_EXT, lba as u64, 1, 512, false) { return false; }
    let data = BUFFER.load(Ordering::Relaxed) as usize as *const u8;
    unsafe { copy_nonoverlapping(data, buffer.as_mut_ptr(), 512) };
    true
}

pub(crate) fn write_sector(lba: u32, buffer: &[u8; 512]) -> bool {
    if !active() || lba >= SECTORS.load(Ordering::Relaxed) { return false; }
    let data = BUFFER.load(Ordering::Relaxed) as usize as *mut u8;
    unsafe { copy_nonoverlapping(buffer.as_ptr(), data, 512) };
    command(WRITE_DMA_EXT, lba as u64, 1, 512, true) && command(FLUSH_CACHE_EXT, 0, 0, 0, false)
}
