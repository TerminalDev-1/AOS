#![no_std]

pub mod emblem;

pub const BOOT_INFO_VERSION: u32 = 5;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BootInfo {
    pub version: u32,
    /// UEFI GOP pixel format: 0=RGB, 1=BGR, 2=bitmask, 3=blit-only.
    pub pixel_format: u32,
    pub framebuffer: *mut u8,
    pub framebuffer_size: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub memory_map: *const u8,
    pub memory_map_size: usize,
    pub descriptor_size: usize,
    /// A clean writable-in-RAM FAT12 seed, used when no ATA data disk exists.
    pub ramdisk: *mut u8,
    pub ramdisk_size: usize,
    /// A pristine copy of the FAT12 seed, for AOS Setup to write to a new disk.
    pub seed: *mut u8,
    pub seed_size: usize,
    /// This loader's BOOTX64.EFI file, for AOS Setup to install (null if unread).
    pub loader_image: *mut u8,
    pub loader_image_size: usize,
    /// 0 = the kernel built into the loader, 1 = KERNEL.ELF from AOS Update.
    pub kernel_source: u32,
    /// Non-zero when the loader was started from installation media (a USB
    /// stick or an optical disc): AOS then runs live and leaves the internal
    /// disk alone until Setup installs onto it.
    pub install_media: u32,
    /// Physical address of the ACPI RSDP (0 if the firmware gave none), so the
    /// kernel can power the machine off through ACPI.
    pub rsdp: usize,
}
