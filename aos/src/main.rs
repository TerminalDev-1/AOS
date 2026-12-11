#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use boot_protocol::{BOOT_INFO_VERSION, BootInfo};
use core::ptr::{copy_nonoverlapping, write_bytes};
use core::time::Duration;
use uefi::mem::memory_map::{MemoryMap, MemoryType};
use uefi::prelude::*;
use uefi::proto::console::gop::{BltOp, BltPixel, BltRegion, EdidDiscovered, GraphicsOutput};
use uefi::{Status, boot};

const KERNEL: &[u8] = include_bytes!("../out/kernel.elf");
const SEED: &[u8] = include_bytes!("../out/seed.img");
const PAGE: usize = 4096;

fn sin_f32(x: f32) -> f32 {
    // Range-reduce to [-pi, pi], then a 7th-order odd polynomial.
    const TAU: f32 = 6.283_185_3;
    const PI: f32 = 3.141_592_7;
    let mut x = x % TAU;
    if x > PI { x -= TAU; } else if x < -PI { x += TAU; }
    let mut y = x;
    if y > PI / 2.0 { y = PI - y; } else if y < -PI / 2.0 { y = -PI - y; }
    let y2 = y * y;
    y * (1.0 - y2 / 6.0 * (1.0 - y2 / 20.0 * (1.0 - y2 / 42.0)))
}

fn smooth(t: i32, len: i32) -> u32 {
    // Smoothstep 0..=255 for t in 0..len.
    if t <= 0 { return 0; }
    if t >= len { return 255; }
    let x = t as u64 * 1024 / len as u64;
    ((x * x * (3 * 1024 - 2 * x)) * 255 / (1024 * 1024 * 1024)) as u32
}

/// AOS boot screen: the AOS emblem fades in on black and a ring of five white
/// dots chases round underneath it, slow at the bottom and fast over the top.
fn render_boot_logo(graphics: &mut GraphicsOutput, width: usize, height: usize) {
    const BG: (u32, u32, u32) = (7, 9, 14);
    let bg = BltPixel::new(BG.0 as u8, BG.1 as u8, BG.2 as u8);
    let _ = graphics.blt(BltOp::VideoFill { color: bg, dest: (0, 0), dims: (width, height) });

    // The emblem, composited once at full strength: a white A, blue bolt.
    let scale = (height / 200).max(2);
    let size = boot_protocol::emblem::UNITS * scale;
    let sp = 96usize;
    let top = height.saturating_sub(size + 40 + sp) / 2;
    let (ex, ey) = (width.saturating_sub(size) / 2, top);
    let mut full = vec![(0u32, 0u32, 0u32); size * size];
    let layers = [[244u32, 247, 255], [47, 145, 255], [25, 133, 255], [62, 184, 255]];
    for row in 0..size {
        for col in 0..size {
            let ink = boot_protocol::emblem::ink(col, row, scale);
            let (mut r, mut g, mut b) = BG;
            for (alpha, colour) in ink.into_iter().zip(layers) {
                let a = alpha as u32;
                if a == 0 { continue; }
                r = (r * (255 - a) + colour[0] * a) / 255;
                g = (g * (255 - a) + colour[1] * a) / 255;
                b = (b * (255 - a) + colour[2] * a) / 255;
            }
            full[row * size + col] = (r, g, b);
        }
    }
    let mut frame = vec![bg; size * size];
    let mut spin = vec![bg; sp * sp];
    let (spx, spy) = (width.saturating_sub(sp) / 2, ey + size + 40);

    const FADE_IN: i32 = 16;
    const TOTAL: i32 = 90;
    for f in 0..TOTAL {
        let fade = smooth(f + 1, FADE_IN);
        for (pixel, &(r, g, b)) in frame.iter_mut().zip(full.iter()) {
            let mix = |bg: u32, c: u32| (bg * (255 - fade) + c * fade) / 255;
            *pixel = BltPixel::new(mix(BG.0, r) as u8, mix(BG.1, g) as u8, mix(BG.2, b) as u8);
        }
        let _ = graphics.blt(BltOp::BufferToVideo {
            buffer: &frame, src: BltRegion::Full, dest: (ex, ey), dims: (size, size),
        });

        for p in spin.iter_mut() { *p = bg; }
        let period = 42.0f32;
        let centre = sp as f32 / 2.0;
        let ring = 30.0f32;
        for dot in 0..5 {
            // Start already in orbit, so the dots never begin stacked.
            let t = (f as f32 + period - dot as f32 * 5.0) / period;
            let phase = t - (t as i32) as f32;
            let tau = 6.283_185_3f32;
            let angle = tau * (phase - 0.06 * sin_f32(tau * phase));
            let (px, py) = (centre + sin_f32(angle) * -ring, centre + sin_f32(angle + tau / 4.0) * ring);
            let level = fade.max(160) as f32;
            for yy in (py as i32 - 6).max(0)..(py as i32 + 7).min(sp as i32) {
                for xx in (px as i32 - 6).max(0)..(px as i32 + 7).min(sp as i32) {
                    let ex = xx as f32 + 0.5 - px;
                    let ey = yy as f32 + 0.5 - py;
                    let dist2 = ex * ex + ey * ey;
                    let cover = if dist2 <= 12.25 { 1.0 } else if dist2 >= 20.25 { 0.0 }
                                else { (20.25 - dist2) / 8.0 };
                    if cover <= 0.0 { continue; }
                    let a = (cover * level) as u32;
                    let q = &mut spin[yy as usize * sp + xx as usize];
                    let mix = |o: u8| ((o as u32 * (255 - a) + 255 * a) / 255) as u8;
                    *q = BltPixel::new(mix(q.red), mix(q.green), mix(q.blue));
                }
            }
        }
        let _ = graphics.blt(BltOp::BufferToVideo {
            buffer: &spin, src: BltRegion::Full, dest: (spx, spy), dims: (sp, sp),
        });
        boot::stall(Duration::from_millis(14));
    }
}

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset + 4)?.try_into().ok()?))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?))
}

/// The resolution run.py asks for through QEMU's firmware configuration
/// device (`-fw_cfg name=opt/aos/resolution,string=WxH`). On other machines
/// the device is absent and the firmware's default mode is kept.
/// The display's native resolution, from the first detailed timing of the
/// EDID the firmware read from it (the panel's preferred mode).
fn native_resolution(screen: Handle) -> Option<(usize, usize)> {
    let params = boot::OpenProtocolParams { handle: screen, agent: boot::image_handle(), controller: None };
    let discovered = unsafe {
        boot::open_protocol::<EdidDiscovered>(params, boot::OpenProtocolAttributes::GetProtocol)
    }.ok()?;
    let edid = discovered.edid()?;
    if edid.len() < 128 || edid[..8] != [0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0] { return None; }
    let width = edid[56] as usize | (edid[58] as usize & 0xf0) << 4;
    let height = edid[59] as usize | (edid[61] as usize & 0xf0) << 4;
    (width > 0 && height > 0).then_some((width, height))
}

/// QEMU's fw_cfg device answers with its signature; real PCs read back 0xff.
fn running_in_qemu() -> bool {
    unsafe { core::arch::asm!("out dx, ax", in("dx") 0x510u16, in("ax") 0u16) }
    let mut signature = [0u8; 4];
    for byte in signature.iter_mut() {
        unsafe { core::arch::asm!("in al, dx", out("al") *byte, in("dx") 0x511u16) }
    }
    signature == *b"QEMU"
}

fn requested_resolution() -> Option<(usize, usize)> {
    fn select(key: u16) {
        unsafe { core::arch::asm!("out dx, ax", in("dx") 0x510u16, in("ax") key) }
    }
    fn read() -> u8 {
        let value: u8;
        unsafe { core::arch::asm!("in al, dx", out("al") value, in("dx") 0x511u16) }
        value
    }
    select(0);
    if [read(), read(), read(), read()] != *b"QEMU" { return None; }
    select(0x19);
    let count = u32::from_be_bytes([read(), read(), read(), read()]);
    let mut key = None;
    let mut size = 0usize;
    for _ in 0..count.min(256) {
        let entry_size = u32::from_be_bytes([read(), read(), read(), read()]) as usize;
        let entry_key = u16::from_be_bytes([read(), read()]);
        let _ = (read(), read());
        let mut name = [0u8; 56];
        for byte in name.iter_mut() { *byte = read(); }
        if name.starts_with(b"opt/aos/resolution\0") {
            key = Some(entry_key);
            size = entry_size;
        }
    }
    select(key?);
    let mut text = [0u8; 16];
    for byte in text.iter_mut().take(size.min(16)) { *byte = read(); }
    let mut parts = text[..size.min(16)].split(|&b| b == b'x');
    let number = |part: Option<&[u8]>| -> Option<usize> {
        let digits = part?;
        let mut n = 0usize;
        for &d in digits.iter().take_while(|&&d| d != 0) {
            if !d.is_ascii_digit() { return None; }
            n = n * 10 + (d - b'0') as usize;
        }
        (n > 0).then_some(n)
    };
    Some((number(parts.next())?, number(parts.next())?))
}

const VERSION_TAG: &[u8] = b"AOS-KERNEL-VERSION:";

/// The kernel's version as (major, minor, patch), read from the marker it embeds.
fn kernel_version(elf: &[u8]) -> Option<u32> {
    let at = elf.windows(VERSION_TAG.len()).position(|w| w == VERSION_TAG)? + VERSION_TAG.len();
    let digits = elf.get(at..)?.strip_prefix(b"preview-")?;
    let end = digits.iter().position(|b| !b.is_ascii_digit())?;
    if end == 0 || end > 6 { return None; }
    Some(digits[..end].iter().fold(0u32, |n, d| n * 10 + (d - b'0') as u32))
}

/// Where the kernel being booted came from (BootInfo::kernel_source).
const SOURCE_UPDATE: u32 = 1;
const SOURCE_TEST: u32 = 2;

/// A kernel written by AOS Update to the root of a FAT volume. A test
/// update (TESTKERN.ELF) wins and is booted whatever its version; AOS removes
/// it after this boot. Otherwise KERNEL.ELF is used when it is a newer
/// preview build than the one built into the loader.
fn updated_kernel() -> Option<(alloc::vec::Vec<u8>, u32)> {
    use uefi::proto::media::fs::SimpleFileSystem;
    let builtin = kernel_version(KERNEL)?;
    let mut newer = None;
    for handle in boot::find_handles::<SimpleFileSystem>().ok()? {
        let Ok(proto) = boot::open_protocol_exclusive::<SimpleFileSystem>(handle) else { continue };
        let mut fs = uefi::fs::FileSystem::new(proto);
        if let Ok(test) = fs.read(uefi::fs::Path::new(uefi::cstr16!("\\TESTKERN.ELF"))) {
            if test.get(0..4) == Some(&b"\x7fELF"[..]) && kernel_version(&test).is_some() {
                uefi::println!("AOS: booting the test update");
                return Some((test, SOURCE_TEST));
            }
        }
        let Ok(candidate) = fs.read(uefi::fs::Path::new(uefi::cstr16!("\\KERNEL.ELF"))) else { continue };
        if candidate.get(0..4) != Some(&b"\x7fELF"[..]) { continue; }
        if let Some(version) = kernel_version(&candidate) {
            if version > builtin && newer.is_none() {
                uefi::println!("AOS: using updated kernel, preview build {}", version);
                newer = Some((candidate, SOURCE_UPDATE));
            }
        }
    }
    newer
}

/// True when this loader was started from installation media: a USB stick or
/// an optical disc. AOS then runs live from RAM and never touches the internal
/// disk except through Setup.
fn from_install_media() -> bool {
    use uefi::proto::device_path::{DeviceSubType, DeviceType, LoadedImageDevicePath};
    let handle = boot::image_handle();
    let params = boot::OpenProtocolParams { handle, agent: handle, controller: None };
    let Ok(path) = (unsafe {
        boot::open_protocol::<LoadedImageDevicePath>(params, boot::OpenProtocolAttributes::GetProtocol)
    }) else { return false };
    path.node_iter().any(|node| matches!(node.full_type(),
        (DeviceType::MESSAGING, DeviceSubType::MESSAGING_USB)
        | (DeviceType::MESSAGING, DeviceSubType::MESSAGING_USB_CLASS)
        | (DeviceType::MESSAGING, DeviceSubType::MESSAGING_USB_WWID)
        | (DeviceType::MEDIA, DeviceSubType::MEDIA_CD_ROM)))
}

/// This loader's own BOOTX64.EFI, which AOS Setup copies to the target disk.
fn own_image() -> Option<alloc::vec::Vec<u8>> {
    let proto = boot::get_image_file_system(boot::image_handle()).ok()?;
    let mut fs = uefi::fs::FileSystem::new(proto);
    fs.read(uefi::fs::Path::new(uefi::cstr16!("\\EFI\\BOOT\\BOOTX64.EFI"))).ok()
}

fn copy_to_pages(bytes: &[u8]) -> Option<*mut u8> {
    if bytes.is_empty() { return None; }
    let pages = boot::allocate_pages(boot::AllocateType::MaxAddress(BELOW_4_GIB), MemoryType::LOADER_DATA,
                                     bytes.len().div_ceil(PAGE)).ok()?;
    unsafe { copy_nonoverlapping(bytes.as_ptr(), pages.as_ptr(), bytes.len()) };
    Some(pages.as_ptr())
}

fn load_kernel(elf: &[u8]) -> Result<usize, Status> {
    if elf.get(0..4) != Some(&b"\x7fELF"[..]) || elf.get(4) != Some(&2)
        || elf.get(5) != Some(&1) || u16_at(elf, 18) != Some(62)
    {
        return Err(Status::LOAD_ERROR);
    }
    let phoff = u64_at(elf, 32).ok_or(Status::LOAD_ERROR)? as usize;
    let phsize = u16_at(elf, 54).ok_or(Status::LOAD_ERROR)? as usize;
    let phnum = u16_at(elf, 56).ok_or(Status::LOAD_ERROR)? as usize;
    let entry = u64_at(elf, 24).ok_or(Status::LOAD_ERROR)? as usize;
    if phsize < 56 || phnum == 0 {
        return Err(Status::LOAD_ERROR);
    }
    let mut start = usize::MAX;
    let mut end = 0usize;
    for i in 0..phnum {
        let ph = phoff.checked_add(i.checked_mul(phsize).ok_or(Status::LOAD_ERROR)?)
            .ok_or(Status::LOAD_ERROR)?;
        if u32_at(elf, ph) != Some(1) {
            continue;
        }
        let address = u64_at(elf, ph + 16).ok_or(Status::LOAD_ERROR)? as usize;
        let memory_size = u64_at(elf, ph + 40).ok_or(Status::LOAD_ERROR)? as usize;
        start = start.min(address & !(PAGE - 1));
        end = end.max(address.checked_add(memory_size).ok_or(Status::LOAD_ERROR)?);
    }
    if start == usize::MAX || entry < start || entry >= end {
        return Err(Status::LOAD_ERROR);
    }
    let page_end = end.checked_add(PAGE - 1).ok_or(Status::LOAD_ERROR)? & !(PAGE - 1);
    let pages = (page_end - start) / PAGE;
    boot::allocate_pages(boot::AllocateType::Address(start as u64),
                         MemoryType::LOADER_DATA, pages).map_err(|e| e.status())?;
    unsafe { write_bytes(start as *mut u8, 0, pages * PAGE) };
    for i in 0..phnum {
        let ph = phoff + i * phsize;
        if u32_at(elf, ph) != Some(1) {
            continue;
        }
        let file_offset = u64_at(elf, ph + 8).ok_or(Status::LOAD_ERROR)? as usize;
        let address = u64_at(elf, ph + 16).ok_or(Status::LOAD_ERROR)? as usize;
        let file_size = u64_at(elf, ph + 32).ok_or(Status::LOAD_ERROR)? as usize;
        let memory_size = u64_at(elf, ph + 40).ok_or(Status::LOAD_ERROR)? as usize;
        if file_size > memory_size || address < start || address + memory_size > page_end {
            return Err(Status::LOAD_ERROR);
        }
        let data = elf.get(file_offset..file_offset + file_size).ok_or(Status::LOAD_ERROR)?;
        unsafe { copy_nonoverlapping(data.as_ptr(), address as *mut u8, data.len()) };
    }
    Ok(entry)
}

/// Stops on screen with the reason. Returning an error to the firmware would
/// make it boot the next entry (often another OS) with no trace of why.
fn halt(screen: Option<Handle>, reason: &str, status: Status) -> ! {
    // The loader held the screen exclusively for the boot logo, which
    // detaches the firmware's text console: reconnect it, then repaint.
    if let Some(handle) = screen {
        let _ = boot::connect_controller(handle, &[], None, true);
    }
    uefi::system::with_stdout(|out| { let _ = out.reset(false); let _ = out.clear(); });
    uefi::println!("AOS could not start: {} ({:?})", reason, status);
    uefi::println!("Hold the power button to turn the computer off.");
    loop { boot::stall(Duration::from_secs(1)); }
}

/// The kernel maps only the first 4 GiB, so everything it is handed lives below.
const BELOW_4_GIB: u64 = 0xffff_ffff;

#[entry]
fn main() -> Status {
    if uefi::helpers::init().is_err() {
        return Status::ABORTED;
    }
    uefi::println!("AOS: displaying boot logo before kernel load");
    let Ok(handle) = boot::get_handle_for_protocol::<GraphicsOutput>() else {
        halt(None, "this computer's firmware has no graphics output (GOP)", Status::UNSUPPORTED);
    };
    let Ok(mut graphics) = boot::open_protocol_exclusive::<GraphicsOutput>(handle) else {
        halt(Some(handle), "could not open the graphics output", Status::DEVICE_ERROR);
    };
    // QEMU: the size run.py asked for. A real PC: the panel's native mode,
    // instead of whatever (often low, stretched) mode the firmware left.
    let wanted = requested_resolution()
        .or_else(|| native_resolution(handle).inspect(|(w, h)|
            uefi::println!("AOS: screen reports native {}x{}", w, h)))
        .or_else(|| {
            // A real PC without EDID: a laptop's largest mode is its panel.
            if running_in_qemu() { return None; }
            graphics.modes().map(|mode| mode.info().resolution())
                .max_by_key(|(w, h)| w * h)
        });
    if let Some(wanted) = wanted {
        let mode = graphics.modes().find(|mode| mode.info().resolution() == wanted);
        match mode {
            Some(mode) if graphics.set_mode(&mode).is_ok() =>
                uefi::println!("AOS: display mode {}x{}", wanted.0, wanted.1),
            _ => uefi::println!("AOS: display mode {}x{} unavailable", wanted.0, wanted.1),
        }
    }
    let mode = graphics.current_mode_info();
    let (width, height) = mode.resolution();
    render_boot_logo(&mut graphics, width, height);
    let updated = updated_kernel();
    let kernel_source = updated.as_ref().map_or(0, |(_, source)| *source);
    let image = own_image();
    let entry = match load_kernel(updated.as_ref().map_or(KERNEL, |(elf, _)| elf.as_slice()))
        .or_else(|_| load_kernel(KERNEL)) {
        Ok(entry) => entry,
        Err(status) => {
            drop(graphics);
            halt(Some(handle), "could not load the kernel into memory at 0x04000000", status)
        }
    };
    let Ok(ramdisk) = boot::allocate_pages(boot::AllocateType::MaxAddress(BELOW_4_GIB),
                                          MemoryType::LOADER_DATA,
                                          SEED.len().div_ceil(PAGE)) else {
        drop(graphics);
        halt(Some(handle), "not enough memory for the live disk", Status::OUT_OF_RESOURCES);
    };
    unsafe { copy_nonoverlapping(SEED.as_ptr(), ramdisk.as_ptr(), SEED.len()) };
    let seed_copy = copy_to_pages(SEED).unwrap_or(core::ptr::null_mut());
    let (installer, installer_size) = match image.as_deref().and_then(|bytes|
        copy_to_pages(bytes).map(|pointer| (pointer, bytes.len()))) {
        Some(found) => found,
        None => (core::ptr::null_mut(), 0),
    };
    drop(image);
    drop(updated);
    let mut framebuffer = graphics.frame_buffer();
    let mut info = BootInfo {
        version: BOOT_INFO_VERSION,
        pixel_format: mode.pixel_format() as u32,
        framebuffer: framebuffer.as_mut_ptr(),
        framebuffer_size: framebuffer.size(),
        width,
        height,
        stride: mode.stride(),
        memory_map: core::ptr::null(),
        memory_map_size: 0,
        descriptor_size: 0,
        ramdisk: ramdisk.as_ptr(),
        ramdisk_size: SEED.len(),
        seed: seed_copy,
        seed_size: SEED.len(),
        loader_image: installer,
        loader_image_size: installer_size,
        kernel_source,
        install_media: from_install_media() as u32,
        rsdp: uefi::system::with_config_table(|tables| {
            let find = |guid| tables.iter().find(|t| t.guid == guid).map(|t| t.address as usize);
            find(uefi::table::cfg::ConfigTableEntry::ACPI2_GUID)
                .or_else(|| find(uefi::table::cfg::ConfigTableEntry::ACPI_GUID))
                .unwrap_or(0)
        }),
    };
    drop(framebuffer);
    drop(graphics);
    let Ok(stack) = boot::allocate_pages(boot::AllocateType::MaxAddress(BELOW_4_GIB),
                                          MemoryType::LOADER_DATA, 16) else {
        halt(Some(handle), "not enough memory for the kernel stack", Status::OUT_OF_RESOURCES);
    };
    let stack_top = (stack.as_ptr() as usize + 16 * PAGE - 8) & !15usize | 8;
    unsafe { (stack_top as *mut usize).write(0) };

    // The final map is allocated before ExitBootServices by the uefi crate.
    // No firmware calls or allocations occur after this point.
    let memory_map = unsafe { boot::exit_boot_services(None) };
    info.memory_map = memory_map.buffer().as_ptr();
    info.memory_map_size = memory_map.buffer().len();
    info.descriptor_size = memory_map.meta().desc_size;
    unsafe {
        core::arch::asm!(
            "mov rsp, {stack}",
            "xor rbp, rbp",
            "jmp {entry}",
            stack = in(reg) stack_top,
            entry = in(reg) entry,
            in("rdi") &info,
            options(noreturn)
        );
    }
}
