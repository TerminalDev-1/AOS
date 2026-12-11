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
const BOOT_LOGO: &[u8] = include_bytes!("../kernel/assets/boot-logo.bin");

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

/// Hue 0..1536 around the colour wheel to a fully saturated neon colour.
fn rainbow(hue: i32) -> (u32, u32, u32) {
    let h = hue.rem_euclid(1536) as u32;
    let f = h % 256;
    // Every channel runs between 40 and 255, so the wheel has no seams.
    let up = 40 + f * 215 / 255;
    let down = 255 - f * 215 / 255;
    match h / 256 {
        0 => (255, up, 40),
        1 => (down, 255, 40),
        2 => (40, 255, up),
        3 => (40, down, 255),
        4 => (up, 40, 255),
        _ => (255, 40, down),
    }
}

fn smooth(t: i32, len: i32) -> u32 {
    // Smoothstep 0..=255 for t in 0..len.
    if t <= 0 { return 0; }
    if t >= len { return 255; }
    let x = t as u64 * 1024 / len as u64;
    ((x * x * (3 * 1024 - 2 * x)) * 255 / (1024 * 1024 * 1024)) as u32
}

fn box_blur(src: &[u16], dst: &mut [u16], w: usize, h: usize, r: usize, horizontal: bool) {
    let (outer, inner) = if horizontal { (h, w) } else { (w, h) };
    let at = |o: usize, i: usize| if horizontal { o * w + i } else { i * w + o };
    let span = (2 * r + 1) as u32;
    for o in 0..outer {
        let mut sum = 0u32;
        for i in 0..=r.min(inner - 1) { sum += src[at(o, i)] as u32; }
        for i in 0..inner {
            dst[at(o, i)] = (sum / span) as u16;
            if i + r + 1 < inner { sum += src[at(o, i + r + 1)] as u32; }
            if i >= r { sum -= src[at(o, i - r)] as u32; }
        }
    }
}

/// AOS boot animation: a silver logo glistens with two rainbow sweeps,
/// then melts into a drifting neon rainbow with a soft glow. A Windows-style
/// ring of orbiting dots spins underneath the whole time.
fn render_boot_logo(graphics: &mut GraphicsOutput, width: usize, height: usize) {
    const BG: (u32, u32, u32) = (7, 9, 18);
    const GLOW: usize = 30;
    let bg = BltPixel::new(BG.0 as u8, BG.1 as u8, BG.2 as u8);
    let _ = graphics.blt(BltOp::VideoFill { color: bg, dest: (0, 0), dims: (width, height) });

    let logo_width = u16::from_le_bytes([BOOT_LOGO[0], BOOT_LOGO[1]]) as usize;
    let logo_height = u16::from_le_bytes([BOOT_LOGO[2], BOOT_LOGO[3]]) as usize;
    let display_width = (width * 3 / 5)
        .min(height * 2 * logo_width / (5 * logo_height))
        .max(2);
    let display_height = (display_width * logo_height / logo_width).max(2);

    // Canvas = logo plus room for its glow.
    let cw = (display_width + 2 * GLOW).min(width);
    let ch = (display_height + 2 * GLOW).min(height);
    let cx0 = (width - cw) / 2;
    let cy0 = (height.saturating_sub(ch)) / 2 - (height / 14).min((height - ch) / 2);
    let mut alpha = vec![0u8; cw * ch];
    for y in 0..display_height {
        let sy = y * (logo_height - 1) * 256 / (display_height - 1);
        let (y0, fy) = (sy / 256, (sy % 256) as u32);
        let y1 = (y0 + 1).min(logo_height - 1);
        for x in 0..display_width {
            let sx = x * (logo_width - 1) * 256 / (display_width - 1);
            let (x0, fx) = (sx / 256, (sx % 256) as u32);
            let x1 = (x0 + 1).min(logo_width - 1);
            let a = |px: usize, py: usize| BOOT_LOGO[4 + py * logo_width + px] as u32;
            let v = ((a(x0, y0) * (256 - fx) + a(x1, y0) * fx) * (256 - fy)
                + (a(x0, y1) * (256 - fx) + a(x1, y1) * fx) * fy) / 65536;
            let (cx, cy) = (x + GLOW, y + GLOW);
            if cx < cw && cy < ch { alpha[cy * cw + cx] = v.min(255) as u8; }
        }
    }
    // Glow = the logo mask blurred three times (close to a Gaussian).
    let mut glow_a: alloc::vec::Vec<u16> = alpha.iter().map(|&v| v as u16).collect();
    let mut tmp = vec![0u16; cw * ch];
    for _ in 0..3 {
        box_blur(&glow_a, &mut tmp, cw, ch, 9, true);
        box_blur(&tmp, &mut glow_a, cw, ch, 9, false);
    }
    let glow: alloc::vec::Vec<u8> = glow_a.iter().map(|&v| v.min(255) as u8).collect();
    drop(glow_a);
    drop(tmp);

    // Spinner canvas under the logo.
    let sp = 96usize;
    let spx = (width - sp) / 2;
    let spy = (cy0 + ch + (height / 20)).min(height.saturating_sub(sp + 8));
    let mut frame = vec![bg; cw * ch];
    let mut spin = vec![bg; sp * sp];

    const FADE_IN: i32 = 10;
    const SWEEP: i32 = 22;
    const MORPH: i32 = 20;
    const HOLD: i32 = 34;
    let sweep1 = FADE_IN;
    let sweep2 = sweep1 + SWEEP;
    let morph = sweep2 + SWEEP;
    let total = morph + MORPH + HOLD;
    let band = 150i32;
    let diag_len = (cw + ch / 2) as i32;

    for f in 0..total {
        let fade = smooth(f + 1, FADE_IN);
        let neon = smooth(f - morph, MORPH);
        let drift = f * 22;
        let sweep_pos = if f >= sweep1 && f < morph {
            let t = (f - sweep1) % SWEEP;
            -band + (diag_len + 2 * band) * t / (SWEEP - 1)
        } else { -10_000 };

        for y in 0..ch {
            for x in 0..cw {
                let i = y * cw + x;
                let a = alpha[i] as u32 * fade / 255;
                let g = glow[i] as u32;
                let (hr, hg, hb) = rainbow(x as i32 * 1536 / cw as i32 + drift);
                let (mut r, mut gg, mut b) = BG;
                // Neon halo.
                if g != 0 && neon != 0 {
                    let k = g * neon / 255 * 150 / 255;
                    r = (r + hr * k / 255).min(255);
                    gg = (gg + hg * k / 255).min(255);
                    b = (b + hb * k / 255).min(255);
                }
                if a != 0 {
                    // Base: cool silver. Neon: rainbow tube with a pale core.
                    let (sr, sg, sb) = (196u32, 202u32, 220u32);
                    let core = a * a / 255;
                    let nr = (hr * (255 - core / 3) + 255 * (core / 3)) / 255;
                    let ng = (hg * (255 - core / 3) + 255 * (core / 3)) / 255;
                    let nb = (hb * (255 - core / 3) + 255 * (core / 3)) / 255;
                    let mut fr = (sr * (255 - neon) + nr * neon) / 255;
                    let mut fg = (sg * (255 - neon) + ng * neon) / 255;
                    let mut fb = (sb * (255 - neon) + nb * neon) / 255;
                    let d = x as i32 + y as i32 / 2 - sweep_pos;
                    if d.abs() < band {
                        // The glisten: a rainbow band with a bright white crest.
                        let t = (band - d.abs()) as u32 * 255 / band as u32;
                        let (br, bgc, bb) = rainbow(d * 1536 / (2 * band) + 768);
                        let crest = if d.abs() < 14 { (14 - d.abs()) as u32 * 255 / 14 } else { 0 };
                        let m = t * t / 255;
                        fr = ((fr * (255 - m) + br * m) / 255 + crest).min(255);
                        fg = ((fg * (255 - m) + bgc * m) / 255 + crest).min(255);
                        fb = ((fb * (255 - m) + bb * m) / 255 + crest).min(255);
                    }
                    r = (r * (255 - a) + fr * a) / 255;
                    gg = (gg * (255 - a) + fg * a) / 255;
                    b = (b * (255 - a) + fb * a) / 255;
                }
                frame[i] = BltPixel::new(r as u8, gg as u8, b as u8);
            }
        }
        let _ = graphics.blt(BltOp::BufferToVideo {
            buffer: &frame, src: BltRegion::Full, dest: (cx0, cy0), dims: (cw, ch),
        });

        // Windows-style spinner: five dots chase each other round a ring,
        // slow at the bottom and fast over the top.
        for p in spin.iter_mut() { *p = bg; }
        let period = 42.0f32;
        let centre = sp as f32 / 2.0;
        let ring = 30.0f32;
        for dot in 0..5 {
            // Start already in orbit (one period in), so the dots never
            // begin stacked on one point and spring apart.
            let t = (f as f32 + period - dot as f32 * 5.0) / period;
            let phase = t - (t as i32) as f32;
            let tau = 6.283_185_3f32;
            let angle = tau * (phase - 0.06 * sin_f32(tau * phase));
            let dx = sin_f32(angle) * -ring;
            let dy = sin_f32(angle + tau / 4.0) * ring;
            let (px, py) = (centre + dx, centre + dy);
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
                    let (tr, tg, tb) = if neon > 0 {
                        let (nr, ng, nb) = rainbow(dot * 300 + drift);
                        ((255 * (255 - neon) + nr * neon) / 255,
                         (255 * (255 - neon) + ng * neon) / 255,
                         (255 * (255 - neon) + nb * neon) / 255)
                    } else { (255, 255, 255) };
                    let q = &mut spin[yy as usize * sp + xx as usize];
                    let mix = |o: u8, n: u32| ((o as u32 * (255 - a) + n * a) / 255) as u8;
                    *q = BltPixel::new(mix(q.red, tr), mix(q.green, tg), mix(q.blue, tb));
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
