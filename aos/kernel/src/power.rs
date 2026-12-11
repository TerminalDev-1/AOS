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
