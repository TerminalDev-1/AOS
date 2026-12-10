#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec;
use boot_protocol::{BOOT_INFO_VERSION, BootInfo};
use core::ptr::{copy_nonoverlapping, write_bytes};
use core::time::Duration;
use uefi::mem::memory_map::{MemoryMap, MemoryType};
use uefi::prelude::*;
use uefi::proto::console::gop::{BltOp, BltPixel, BltRegion, GraphicsOutput};
use uefi::{Status, boot};

const KERNEL: &[u8] = include_bytes!("../out/kernel.elf");
const SEED: &[u8] = include_bytes!("../out/seed.img");
const PAGE: usize = 4096;
const BOOT_LOGO: &[u8] = include_bytes!("../kernel/assets/boot-logo.bin");

fn isqrt_u64(n: u64) -> u64 {
    if n < 2 {
        return n;
    }
    let mut x = 1u64 << ((64 - n.leading_zeros()).div_ceil(2));
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return x;
        }
        x = next;
    }
}

fn ease_out_cubic(t: u32, max_t: u32) -> u32 {
    // Returns 0..=255
    if t >= max_t {
        return 255;
    }
    let inv = (max_t - t) as u64;
    let m = max_t as u64;
    let inv3 = inv * inv * inv;
    let m3 = m * m * m;
    (255 - (inv3 * 255) / m3) as u32
}

fn render_boot_logo(graphics: &mut GraphicsOutput, width: usize, height: usize) {
    const BG: (u32, u32, u32) = (11, 15, 26);
    let _ = graphics.blt(BltOp::VideoFill {
        color: BltPixel::new(BG.0 as u8, BG.1 as u8, BG.2 as u8),
        dest: (0, 0),
        dims: (width, height),
    });

    let logo_width = u16::from_le_bytes([BOOT_LOGO[0], BOOT_LOGO[1]]) as usize;
    let logo_height = u16::from_le_bytes([BOOT_LOGO[2], BOOT_LOGO[3]]) as usize;
    let display_width = (width * 4 / 5)
        .min(height * 3 * logo_width / (5 * logo_height))
        .max(2);
    let display_height = (display_width * logo_height / logo_width).max(2);

    // Precompute the bilinearly scaled logo alpha mask once in RAM.
    let mut logo_alpha = vec![0u8; display_width * display_height];
    for y in 0..display_height {
        let sy = y * (logo_height - 1) * 256 / (display_height - 1);
        let y0 = sy / 256;
        let y1 = (y0 + 1).min(logo_height - 1);
        let fy = (sy % 256) as u32;
        for x in 0..display_width {
            let sx = x * (logo_width - 1) * 256 / (display_width - 1);
            let x0 = sx / 256;
            let x1 = (x0 + 1).min(logo_width - 1);
            let fx = (sx % 256) as u32;
            let a = |px: usize, py: usize| BOOT_LOGO[4 + py * logo_width + px] as u32;
            let alpha = ((a(x0, y0) * (256 - fx) + a(x1, y0) * fx) * (256 - fy)
                + (a(x0, y1) * (256 - fx) + a(x1, y1) * fx) * fy)
                / 65536;
            logo_alpha[y * display_width + x] = alpha.min(255) as u8;
        }
    }

    // Animation canvas centered on screen: logo + subtle top/side glow + bottom progress bar & dots.
    let pad_x = 48usize.min(width.saturating_sub(display_width) / 2);
    let pad_top = 56usize.min(height.saturating_sub(display_height) / 3);
    let bar_gap = (height / 14).clamp(28, 56);
    let bar_height = 10usize;
    let dots_gap = 26usize;
    let pad_bottom = bar_gap + bar_height + dots_gap + 24;

    let canvas_w = (display_width + pad_x * 2).min(width);
    let canvas_h = (pad_top + display_height + pad_bottom).min(height);
    let canvas_x = width.saturating_sub(canvas_w) / 2;
    let canvas_y = height.saturating_sub(canvas_h) / 2;
    let logo_ox = (canvas_w - display_width) / 2;
    let logo_oy = pad_top;

    let bar_w = (display_width * 48 / 100).clamp(180, canvas_w.saturating_sub(32));
    let bar_x = (canvas_w - bar_w) / 2;
    let bar_y = (logo_oy + display_height + bar_gap).min(canvas_h.saturating_sub(bar_height + 24));
    let dots_y = (bar_y + bar_height + dots_gap).min(canvas_h.saturating_sub(10));

    // Precompute elliptical ambient glow falloff map (0..=255) strictly inside canvas bounds.
    let cx = (canvas_w / 2) as i64;
    let cy = (logo_oy + display_height / 2) as i64;
    let glow_rx = (cx - 4).max(1);
    let glow_ry = (cy - 4).min(canvas_h as i64 - 4 - cy).max(1);
    let mut glow_map = vec![0u8; canvas_w * canvas_h];
    for y in 0..canvas_h {
        let dy = (y as i64 - cy) * 256 / glow_ry;
        let dy2 = dy * dy;
        let row_off = y * canvas_w;
        for x in 0..canvas_w {
            let dx = (x as i64 - cx) * 256 / glow_rx;
            let dist2 = dx * dx + dy2;
            if dist2 < 65536 {
                let falloff = (65536 - dist2) as u64;
                glow_map[row_off + x] = ((falloff * falloff * 255) / (65536 * 65536)) as u8;
            }
        }
    }

    // Precompute anti-aliased rounded pill coverage mask for the progress bar once.
    let rad = ((bar_height as i64 - 1) / 2).max(1);
    let max_d = rad * 4;
    let mut bar_mask = vec![0u8; bar_w * bar_height];
    for by in 0..bar_height {
        let clamped_y = (by as i64).clamp(rad, (bar_height as i64 - 1 - rad).max(rad));
        for bx in 0..bar_w {
            let clamped_x = (bx as i64).clamp(rad, (bar_w as i64 - 1 - rad).max(rad));
            let ddx = (bx as i64 - clamped_x) * 4;
            let ddy = (by as i64 - clamped_y) * 4;
            let dist = isqrt_u64((ddx * ddx + ddy * ddy) as u64) as i64;
            if dist <= max_d + 2 {
                bar_mask[by * bar_w + bx] = if dist <= max_d - 2 {
                    255
                } else {
                    ((max_d + 2 - dist) * 255 / 4).clamp(0, 255) as u8
                };
            }
        }
    }

    // Precompute 9x9 anti-aliased dot coverage mask once.
    let mut dot_mask = [0u8; 81];
    for py in 0..9i64 {
        for px in 0..9i64 {
            let ddx = (px - 4) * 4;
            let ddy = (py - 4) * 4;
            let dist = isqrt_u64((ddx * ddx + ddy * ddy) as u64) as i64;
            if dist <= 13 {
                dot_mask[(py * 9 + px) as usize] = if dist <= 9 {
                    255
                } else {
                    ((13 - dist) * 255 / 4).clamp(0, 255) as u8
                };
            }
        }
    }

    let mut frame_buf = vec![BltPixel::new(BG.0 as u8, BG.1 as u8, BG.2 as u8); canvas_w * canvas_h];
    let total_frames: u32 = 34;

    for frame in 0..total_frames {
        // Phase 0..8: smooth cubic fade-in; 8..28: full logo + animated progress; 28..34: fade-out.
        let master_alpha: u32 = if frame < 8 {
            ease_out_cubic(frame + 1, 8)
        } else if frame < 28 {
            255
        } else {
            255 - ease_out_cubic(frame - 27, total_frames - 28)
        };

        // Diagonal specular shimmer sweeps across the logo on frames 3..19.
        let shimmer_pos: i64 = if (3..=19).contains(&frame) {
            ((frame - 3) as i64) * (display_width as i64 + display_height as i64) / 16
                - (display_height as i64 / 2)
        } else {
            -10_000
        };

        // Progress bar fills smoothly from 0% to 100% across frames 4..28.
        let progress_t = frame.saturating_sub(4).min(24);
        let fill_px = (bar_w as u32 * ease_out_cubic(progress_t, 24) / 255) as usize;
        let comet_x = if fill_px > 4 {
            ((frame * 24) as usize) % (bar_w + 60)
        } else {
            0
        };

        let pulse = 200 + ((frame * 19) % 56);
        let glow_strength = (master_alpha * pulse / 255) * 52 / 255;

        for y in 0..canvas_h {
            let row_off = y * canvas_w;
            let in_logo_y = y >= logo_oy && y < logo_oy + display_height;
            let ly = y.wrapping_sub(logo_oy);
            let in_bar_y = y >= bar_y && y < bar_y + bar_height;
            let by = y.wrapping_sub(bar_y);

            for x in 0..canvas_w {
                let mut r = BG.0;
                let mut g = BG.1;
                let mut b = BG.2;

                let gm = glow_map[row_off + x] as u32;
                if gm != 0 && glow_strength != 0 {
                    let g_alpha = gm * glow_strength / 255;
                    r = (r + (215 * g_alpha) / 255).min(255);
                    g = (g + (34 * g_alpha) / 255).min(255);
                    b = (b + (92 * g_alpha) / 255).min(255);
                }

                if in_logo_y && x >= logo_ox && x < logo_ox + display_width {
                    let lx = x - logo_ox;
                    let raw_a = logo_alpha[ly * display_width + lx] as u32;
                    if raw_a != 0 {
                        let a = raw_a * master_alpha / 255;
                        let diag = lx as i64 + (ly as i64) / 2;
                        let sdist = (diag - shimmer_pos).abs();
                        let sheen = if sdist < 38 {
                            ((38 - sdist) as u32) * 115 / 38
                        } else {
                            0
                        };
                        let fg_r = (236 + sheen / 5).min(255);
                        let fg_g = (46 + sheen).min(255);
                        let fg_b = (64 + sheen).min(255);
                        r = (r * (255 - a) + fg_r * a) / 255;
                        g = (g * (255 - a) + fg_g * a) / 255;
                        b = (b * (255 - a) + fg_b * a) / 255;
                    }
                }

                if in_bar_y && x >= bar_x && x < bar_x + bar_w {
                    let bx = x - bar_x;
                    let cov = bar_mask[by * bar_w + bx] as u32;
                    if cov != 0 {
                        let a = cov * master_alpha / 255;
                        let (mut tr, mut tg, mut tb) = (30u32, 39u32, 62u32);
                        if bx < fill_px {
                            let grad = (bx as u32 * 255) / (bar_w as u32).max(1);
                            tr = (236 * (255 - grad) + 64 * grad) / 255;
                            tg = (52 * (255 - grad) + 156 * grad) / 255;
                            tb = (72 * (255 - grad) + 255 * grad) / 255;
                            let cdist = (bx as isize - comet_x as isize).abs();
                            if cdist < 28 {
                                let boost = ((28 - cdist) as u32) * 140 / 28;
                                tr = (tr + boost).min(255);
                                tg = (tg + boost).min(255);
                                tb = (tb + boost).min(255);
                            }
                        }
                        r = (r * (255 - a) + tr * a) / 255;
                        g = (g * (255 - a) + tg * a) / 255;
                        b = (b * (255 - a) + tb * a) / 255;
                    }
                }

                frame_buf[row_off + x] = BltPixel::new(r as u8, g as u8, b as u8);
            }
        }

        // 5 pulsing loading dots below the progress bar.
        let dot_spacing = 18i64;
        let dots_start_x = (canvas_w as i64) / 2 - 2 * dot_spacing;
        for dot in 0..5i64 {
            let dcx = dots_start_x + dot * dot_spacing;
            let dcy = dots_y as i64;
            let phase = ((frame as i64 * 2 - dot * 3).rem_euclid(20)) as u32;
            let brightness = if phase < 5 {
                90 + phase * 32
            } else if phase < 10 {
                250 - (phase - 5) * 32
            } else {
                90
            };
            let dot_a = brightness * master_alpha / 255;
            for oy in 0..9i64 {
                let py = dcy + oy - 4;
                if py < 0 || py >= canvas_h as i64 { continue; }
                for ox in 0..9i64 {
                    let px = dcx + ox - 4;
                    if px < 0 || px >= canvas_w as i64 { continue; }
                    let cov = dot_mask[(oy * 9 + ox) as usize] as u32;
                    if cov != 0 {
                        let a = cov * dot_a / 255;
                        let idx = py as usize * canvas_w + px as usize;
                        let p = frame_buf[idx];
                        let nr = (p.red as u32 * (255 - a) + 120 * a) / 255;
                        let ng = (p.green as u32 * (255 - a) + 178 * a) / 255;
                        let nb = (p.blue as u32 * (255 - a) + 255 * a) / 255;
                        frame_buf[idx] = BltPixel::new(nr as u8, ng as u8, nb as u8);
                    }
                }
            }
        }

        let _ = graphics.blt(BltOp::BufferToVideo {
            buffer: &frame_buf,
            src: BltRegion::Full,
            dest: (canvas_x, canvas_y),
            dims: (canvas_w, canvas_h),
        });
        boot::stall(Duration::from_millis(28));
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

fn load_kernel() -> Result<usize, Status> {
    let elf = KERNEL;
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

#[entry]
fn main() -> Status {
    if uefi::helpers::init().is_err() {
        return Status::ABORTED;
    }
    uefi::println!("AOS: displaying boot logo before kernel load");
    let Ok(handle) = boot::get_handle_for_protocol::<GraphicsOutput>() else {
        return Status::UNSUPPORTED;
    };
    let Ok(mut graphics) = boot::open_protocol_exclusive::<GraphicsOutput>(handle) else {
        return Status::DEVICE_ERROR;
    };
    let mode = graphics.current_mode_info();
    let (width, height) = mode.resolution();
    render_boot_logo(&mut graphics, width, height);
    let entry = match load_kernel() {
        Ok(entry) => entry,
        Err(status) => {
            uefi::println!("AOS: kernel ELF load failed: {:?}", status);
            return status;
        }
    };
    let Ok(ramdisk) = boot::allocate_pages(boot::AllocateType::AnyPages,
                                          MemoryType::LOADER_DATA,
                                          SEED.len().div_ceil(PAGE)) else {
        return Status::OUT_OF_RESOURCES;
    };
    unsafe { copy_nonoverlapping(SEED.as_ptr(), ramdisk.as_ptr(), SEED.len()) };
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
    };
    drop(framebuffer);
    drop(graphics);
    let Ok(stack) = boot::allocate_pages(boot::AllocateType::AnyPages,
                                          MemoryType::LOADER_DATA, 16) else {
        return Status::OUT_OF_RESOURCES;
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
