//! CPU power management for AMD family 15h processors (the ThinkPad E555's
//! APU): while the desktop is idle the processor is held in its lowest
//! P-state (lowest clock and voltage) and returns to the fastest one when
//! the load rises. It also reads the processor's temperature sensor. Every
//! register used here is checked for first (vendor, family and the hardware
//! P-state feature bit), so other processors, QEMU included, are left alone.

use super::*;
use core::arch::x86_64::{__cpuid, CpuidResult};

const MSR_PSTATE_LIMIT: u32 = 0xc001_0061;
const MSR_PSTATE_CONTROL: u32 = 0xc001_0062;
const MSR_PSTATE_STATUS: u32 = 0xc001_0063;

static LOWEST: AtomicU8 = AtomicU8::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static LOW_NOW: AtomicBool = AtomicBool::new(false);
static SENSOR: AtomicBool = AtomicBool::new(false);

fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high,
                  options(nomem, nostack)) };
    (high as u64) << 32 | low as u64
}

fn wrmsr(msr: u32, value: u64) {
    unsafe { asm!("wrmsr", in("ecx") msr, in("eax") value as u32,
                  in("edx") (value >> 32) as u32, options(nomem, nostack)) };
}

fn pci_config(device: u32, function: u32, offset: u32) -> u32 {
    unsafe {
        asm!("out dx, eax", in("dx") 0xcf8u16,
             in("eax") 0x8000_0000u32 | device << 11 | function << 8 | (offset & 0xfc));
        let value: u32;
        asm!("in eax, dx", in("dx") 0xcfcu16, out("eax") value);
        value
    }
}

/// Looks for the processor features and starts in the lowest P-state.
pub(crate) fn init() {
    let CpuidResult { ebx, ecx, edx, .. } = __cpuid(0);
    let amd = ebx == 0x6874_7541 && edx == 0x6974_6e65 && ecx == 0x444d_4163; // AuthenticAMD
    if !amd { return; }
    let eax = __cpuid(1).eax;
    let family = (eax >> 8 & 0xf) + if eax >> 8 & 0xf == 0xf { eax >> 20 & 0xff } else { 0 };
    // The hardware P-state registers below are the family 15h ones.
    if family != 0x15 { return; }
    // Temperature: the northbridge function of this processor (device 0x18, function 3).
    SENSOR.store(pci_config(0x18, 3, 0) & 0xffff == 0x1022, Ordering::Relaxed);
    if __cpuid(0x8000_0000).eax < 0x8000_0007 || __cpuid(0x8000_0007).edx & 1 << 7 == 0 { return; }
    let lowest = (rdmsr(MSR_PSTATE_LIMIT) >> 4 & 7) as u8;
    LOWEST.store(lowest, Ordering::Relaxed);
    ENABLED.store(true, Ordering::Relaxed);
    serial_write(b"AOS power: AMD hardware P-states, lowest is P");
    serial_hex(lowest as u64);
    serial_write(b"\r\n");
    set_idle(true);
}

/// Holds the lowest P-state (`true`) or the fastest one (`false`).
pub(crate) fn set_idle(idle: bool) {
    if !ENABLED.load(Ordering::Relaxed) || LOW_NOW.load(Ordering::Relaxed) == idle { return; }
    LOW_NOW.store(idle, Ordering::Relaxed);
    let target = if idle { LOWEST.load(Ordering::Relaxed) as u64 } else { 0 };
    wrmsr(MSR_PSTATE_CONTROL, target);
}

/// Adjusts the P-state to the processor load in percent, with hysteresis.
pub(crate) fn follow_load(load: u64) {
    if load >= 50 { set_idle(false); } else if load < 20 { set_idle(true); }
}

/// The P-state the processor is in, when P-states are in use.
pub(crate) fn state() -> Option<u8> {
    ENABLED.load(Ordering::Relaxed).then(|| (rdmsr(MSR_PSTATE_STATUS) & 7) as u8)
}

/// The processor temperature in degrees Celsius, when the sensor is there.
pub(crate) fn temperature() -> Option<u32> {
    if !SENSOR.load(Ordering::Relaxed) { return None; }
    let tenths = (pci_config(0x18, 3, 0xa4) >> 21) * 125 / 100; // 0.125 degree steps
    let degrees = tenths / 10;
    (1..120).contains(&degrees).then_some(degrees)
}

// ------------------------------------------------------------ ACPI power off

fn phys_u32(addr: usize) -> u32 { unsafe { core::ptr::read_unaligned(addr as *const u32) } }
fn phys_u64(addr: usize) -> u64 { unsafe { core::ptr::read_unaligned(addr as *const u64) } }

/// Powers the machine off through ACPI: finds the FADT through the RSDP the
/// firmware handed over, reads the sleep type of the S5 (soft-off) state out
/// of the DSDT, and writes it with the sleep-enable bit to the PM1 control
/// registers. Returns only if the firmware's tables are missing or the write
/// did not power the machine off. Everything is read from identity-mapped
/// memory below 4 GiB and checked before it is touched.
pub(crate) fn acpi_power_off(rsdp: usize) {
    const LIMIT: usize = 0xffff_f000;
    if rsdp == 0 || rsdp >= LIMIT { return; }
    unsafe { if core::slice::from_raw_parts(rsdp as *const u8, 8) != b"RSD PTR " { return; } }
    let revision = unsafe { *((rsdp + 15) as *const u8) };
    let xsdt = if revision >= 2 { phys_u64(rsdp + 24) as usize } else { 0 };
    let (root, wide) = if xsdt != 0 && xsdt < LIMIT { (xsdt, true) } else { (phys_u32(rsdp + 16) as usize, false) };
    if root == 0 || root >= LIMIT { return; }
    let length = phys_u32(root + 4) as usize;
    if length < 36 || length > 0x10000 { return; }
    let step = if wide { 8 } else { 4 };
    let mut fadt = 0usize;
    let mut entry = root + 36;
    while entry + step <= root + length {
        let table = if wide { phys_u64(entry) as usize } else { phys_u32(entry) as usize };
        if table != 0 && table < LIMIT
            && unsafe { core::slice::from_raw_parts(table as *const u8, 4) } == b"FACP" {
            fadt = table;
            break;
        }
        entry += step;
    }
    if fadt == 0 { return; }
    let fadt_len = phys_u32(fadt + 4) as usize;
    let dsdt = if fadt_len >= 148 && phys_u64(fadt + 140) != 0 && (phys_u64(fadt + 140) as usize) < LIMIT {
        phys_u64(fadt + 140) as usize
    } else { phys_u32(fadt + 40) as usize };
    if dsdt == 0 || dsdt >= LIMIT { return; }
    let dsdt_len = phys_u32(dsdt + 4) as usize;
    if dsdt_len < 44 || dsdt_len > 0x400000 { return; }
    let aml = unsafe { core::slice::from_raw_parts(dsdt as *const u8, dsdt_len) };
    // _S5_ is a package: PackageOp, length, count, then the SLP_TYPa and
    // SLP_TYPb values, each a byte (optionally behind a BytePrefix 0x0a).
    let mut types = None;
    let mut i = 36;
    while i + 12 < aml.len() {
        if &aml[i..i + 4] == b"_S5_" && aml[i + 4] == 0x12 {
            let mut p = i + 5;
            p += 1 + ((aml[p] >> 6) & 3) as usize; // PkgLength
            p += 1;                                // NumElements
            let value = |p: &mut usize| {
                if aml[*p] == 0x0a { *p += 1; }
                let v = aml[*p]; *p += 1; v
            };
            let a = value(&mut p);
            let b = value(&mut p);
            types = Some((a as u16, b as u16));
            break;
        }
        i += 1;
    }
    let Some((slp_a, slp_b)) = types else { return };
    let pm1a = phys_u32(fadt + 64) as u16;
    let pm1b = phys_u32(fadt + 68) as u16;

    // Enable ACPI first if the firmware left it off (SCI_EN is bit 0 of PM1a_CNT).
    let smi = phys_u32(fadt + 48) as u16;
    let (enable, disable) = (unsafe { *((fadt + 52) as *const u8) }, unsafe { *((fadt + 53) as *const u8) });
    let _ = disable;
    if pm1a != 0 && inw(pm1a) & 1 == 0 && smi != 0 && enable != 0 {
        outb(smi, enable);
        for _ in 0..3000 { if inw(pm1a) & 1 != 0 { break; } for _ in 0..1000 { core::hint::spin_loop(); } }
    }
    if pm1a != 0 { outw(pm1a, (slp_a << 10) | 1 << 13); }
    if pm1b != 0 { outw(pm1b, (slp_b << 10) | 1 << 13); }
    for _ in 0..50_000_000u32 { core::hint::spin_loop(); }
}
