//! Text, colour blending and shape drawing on the compositor backbuffer.

use super::*;

pub(crate) const FONT_SMALL: &[u8] = include_bytes!("../assets/inter-small.bin");
pub(crate) const FONT_LARGE: &[u8] = include_bytes!("../assets/inter-large.bin");
pub(crate) const ADVANCE_SMALL: &[u8] = include_bytes!("../assets/inter-small-advance.bin");
pub(crate) const ADVANCE_LARGE: &[u8] = include_bytes!("../assets/inter-large-advance.bin");

pub(crate) fn char_advance(byte: u8, scale: usize) -> usize {
    let index = if (32..=126).contains(&byte) { (byte - 32) as usize }
                else { (b'?' - 32) as usize };
    if scale >= 2 { ADVANCE_LARGE[index] as usize }
    else { ADVANCE_SMALL[index] as usize }
}

pub(crate) fn text_width(message: &str, scale: usize) -> usize {
    message.bytes().map(|byte| char_advance(byte, scale)).sum()
}

pub(crate) fn draw_text(info: &BootInfo, x: usize, y: usize, message: &str,
             scale: usize, colour: [u8; 3]) {
    let (atlas, cell_width, cell_height, advances) = if scale >= 2 {
        (FONT_LARGE, 24usize, 28usize, ADVANCE_LARGE)
    } else {
        (FONT_SMALL, 16usize, 18usize, ADVANCE_SMALL)
    };
    let mut pen = x;
    for byte in message.bytes() {
        let index = if (32..=126).contains(&byte) { (byte - 32) as usize }
                    else { (b'?' - 32) as usize };
        let start = index * cell_width * cell_height;
        for row in 0..cell_height {
            for col in 0..cell_width {
                let alpha = atlas[start + row * cell_width + col];
                if alpha != 0 {
                    blend_pixel(info, pen + col, y + row, colour, alpha);
                }
            }
        }
        pen += advances[index] as usize;
    }
}

#[inline]
pub(crate) fn isqrt_u64(n: u64) -> u64 {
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

#[inline]
pub(crate) fn blend_u32(dst: u32, src_packed: u32, alpha: u8) -> u32 {
    if alpha == 255 {
        return src_packed;
    }
    if alpha == 0 {
        return dst;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    let d0 = dst & 0xff;
    let d1 = (dst >> 8) & 0xff;
    let d2 = (dst >> 16) & 0xff;
    let s0 = src_packed & 0xff;
    let s1 = (src_packed >> 8) & 0xff;
    let s2 = (src_packed >> 16) & 0xff;
    let r0 = (d0 * inv + s0 * a) / 255;
    let r1 = (d1 * inv + s1 * a) / 255;
    let r2 = (d2 * inv + s2 * a) / 255;
    r0 | (r1 << 8) | (r2 << 16)
}

pub(crate) fn blend_pixel(info: &BootInfo, x: usize, y: usize, rgb: [u8; 3], alpha: u8) {
    if x >= info.width || y >= info.height || info.pixel_format > 1 || alpha == 0 { return; }
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    if !bb.is_null() {
        let src = pack_rgb(info, rgb);
        unsafe {
            let slot = bb.add(y * info.width + x);
            let old = slot.read();
            slot.write(blend_u32(old, src, alpha));
        }
        mark_dirty(x, y, 1, 1);
        return;
    }
    let offset = (y * info.stride + x) * 4;
    if offset + 4 > info.framebuffer_size { return; }
    let colour = if info.pixel_format == 1 { [rgb[2], rgb[1], rgb[0]] } else { rgb };
    for (channel, value) in colour.into_iter().enumerate() {
        unsafe {
            let component = info.framebuffer.add(offset + channel);
            let old = core::ptr::read_volatile(component) as u16;
            let mixed = (old * (255 - alpha as u16) + value as u16 * alpha as u16) / 255;
            write_volatile(component, mixed as u8);
        }
    }
}

pub(crate) fn put_pixel(info: &BootInfo, x: usize, y: usize, rgb: [u8; 3]) {
    if x >= info.width || y >= info.height || info.pixel_format > 1 { return; }
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    if !bb.is_null() {
        unsafe { bb.add(y * info.width + x).write(pack_rgb(info, rgb)); }
        mark_dirty(x, y, 1, 1);
        return;
    }
    let offset = (y * info.stride + x) * 4;
    if offset + 4 > info.framebuffer_size { return; }
    let colour = if info.pixel_format == 1 { [rgb[2], rgb[1], rgb[0]] } else { rgb };
    for (channel, value) in colour.into_iter().enumerate() {
        unsafe { write_volatile(info.framebuffer.add(offset + channel), value); }
    }
}

pub(crate) fn blend_hline(info: &BootInfo, x: usize, y: usize, width: usize, rgb: [u8; 3], alpha: u8) {
    if y >= info.height || width == 0 || info.pixel_format > 1 { return; }
    let x1 = x.saturating_add(width).min(info.width);
    if x >= x1 { return; }
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    if !bb.is_null() {
        let src = pack_rgb(info, rgb);
        let row_off = y * info.width;
        for px in x..x1 {
            unsafe {
                let slot = bb.add(row_off + px);
                slot.write(blend_u32(slot.read(), src, alpha));
            }
        }
        mark_dirty(x, y, x1 - x, 1);
    } else {
        for px in x..x1 { blend_pixel(info, px, y, rgb, alpha); }
    }
}

/// 2-pass separable box blur (2 iterations = smooth Gaussian-like frosted glass)
/// rendered into BACKBUFFER clipped to an anti-aliased rounded rectangle with tint & specular edge.
pub(crate) fn frosted_glass_rounded_rect(
    info: &BootInfo,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    radius: usize,
    tint_rgb: [u8; 3],
    tint_alpha: u8,
    blur_radius: usize,
) {
    if width == 0 || height == 0 || info.pixel_format > 1 { return; }
    let x1 = x.saturating_add(width).min(info.width);
    let y1 = y.saturating_add(height).min(info.height);
    if x >= x1 || y >= y1 { return; }
    let rw = x1 - x;
    let rh = y1 - y;

    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    let scratch = BLUR_SCRATCH_PTR.load(Ordering::Relaxed) as *mut u32;
    if bb.is_null() || scratch.is_null() || blur_radius == 0 {
        rounded_rect(info, x, y, width, height, radius, tint_rgb, tint_alpha);
        return;
    }

    let stride = info.width;
    let rad = blur_radius.min(rw.saturating_sub(1)).min(rh.saturating_sub(1)).max(1);
    let win = (rad * 2 + 1) as u32;

    // Copy original unblurred region into scratch as source for pass 1, or blur in-place via scratch:
    // Use scratch for intermediate horizontal pass, and write final blurred result into scratch's second half?
    // Even cleaner: we only want to modify pixels INSIDE the rounded rect, so keep original bb intact
    // by doing horizontal pass (bb -> scratch), vertical pass (scratch -> bb? no, corners would bleed!).
    // Fix: do horizontal pass bb -> scratch (reading bb), then vertical pass directly per-pixel inside rounded_rect?
    // Even faster: save/write into scratch with a 2-pass blur:
    // For radius == 0 (taskbar/topbar), the whole rect IS inside, so we can do 2 full iterations directly!
    // For rounded Start menu, only the 4 tiny corner squares outside the radius need preserving;
    // since we already restore START_BG or wallpaper behind it, we can compute the vertical pass into a row buffer
    // and blend into bb ONLY where SDF coverage > 0!
    // Pass 1 (horizontal): bb[x..x1, y..y1] -> scratch[0..rw, 0..rh]
    for ry in 0..rh {
        let src_row = (y + ry) * stride + x;
        let dst_row = ry * rw;
        let mut s0 = 0u32;
        let mut s1 = 0u32;
        let mut s2 = 0u32;
        // Initialize sliding window at rx = 0
        let first_px = unsafe { bb.add(src_row).read() };
        s0 += (first_px & 0xff) * (rad as u32 + 1);
        s1 += ((first_px >> 8) & 0xff) * (rad as u32 + 1);
        s2 += ((first_px >> 16) & 0xff) * (rad as u32 + 1);
        for k in 1..=rad {
            let p = unsafe { bb.add(src_row + k.min(rw - 1)).read() };
            s0 += p & 0xff;
            s1 += (p >> 8) & 0xff;
            s2 += (p >> 16) & 0xff;
        }
        for rx in 0..rw {
            let avg = (s0 / win) | ((s1 / win) << 8) | ((s2 / win) << 16);
            unsafe { scratch.add(dst_row + rx).write(avg); }
            let out_idx = rx.saturating_sub(rad);
            let in_idx = (rx + rad + 1).min(rw - 1);
            let p_out = unsafe { bb.add(src_row + out_idx).read() };
            let p_in = unsafe { bb.add(src_row + in_idx).read() };
            s0 = s0 + (p_in & 0xff) - (p_out & 0xff);
            s1 = s1 + ((p_in >> 8) & 0xff) - ((p_out >> 8) & 0xff);
            s2 = s2 + ((p_in >> 16) & 0xff) - ((p_out >> 16) & 0xff);
        }
    }

    // Pass 2 (vertical) + SDF anti-aliased rounded-rect composite + luminous frosted tint + 1px glass rim!
    let r = radius.min((width - 1) / 2).min((height - 1) / 2) as isize;
    let left = x as isize + r;
    let right = (x + width - 1) as isize - r;
    let top = y as isize + r;
    let bottom = (y + height - 1) as isize - r;
    let r4 = r * 4;
    let tint_packed = pack_rgb(info, tint_rgb);
    let rim_packed = pack_rgb(info, [255, 255, 255]);

    for rx in 0..rw {
        let px = x + rx;
        let mut s0 = 0u32;
        let mut s1 = 0u32;
        let mut s2 = 0u32;
        let first_px = unsafe { scratch.add(rx).read() };
        s0 += (first_px & 0xff) * (rad as u32 + 1);
        s1 += ((first_px >> 8) & 0xff) * (rad as u32 + 1);
        s2 += ((first_px >> 16) & 0xff) * (rad as u32 + 1);
        for k in 1..=rad {
            let p = unsafe { scratch.add(k.min(rh - 1) * rw + rx).read() };
            s0 += p & 0xff;
            s1 += (p >> 8) & 0xff;
            s2 += (p >> 16) & 0xff;
        }
        for ry in 0..rh {
            let py = y + ry;
            let blurred = (s0 / win) | ((s1 / win) << 8) | ((s2 / win) << 16);
            let frosted = blend_u32(blurred, tint_packed, tint_alpha);

            if r == 0 {
                unsafe { bb.add(py * stride + px).write(frosted); }
            } else {
                let nearest_x = (px as isize).clamp(left, right);
                let nearest_y = (py as isize).clamp(top, bottom);
                let dx = (px as isize - nearest_x) * 4;
                let dy = (py as isize - nearest_y) * 4;
                let dist = isqrt_u64((dx * dx + dy * dy) as u64) as isize;
                if dist <= r4 + 2 {
                    let cov = if dist <= r4 - 2 {
                        255u8
                    } else {
                        (((r4 + 2 - dist) * 255) / 4).clamp(0, 255) as u8
                    };
                    // Subtle bright glass rim along the 1px border of the rounded panel
                    let is_rim = dist >= r4 - 5
                        || py == y
                        || py == y + height - 1
                        || px == x
                        || px == x + width - 1;
                    let final_col = if is_rim {
                        blend_u32(frosted, rim_packed, 115)
                    } else {
                        frosted
                    };
                    unsafe {
                        let slot = bb.add(py * stride + px);
                        if cov == 255 {
                            slot.write(final_col);
                        } else {
                            slot.write(blend_u32(slot.read(), final_col, cov));
                        }
                    }
                }
            }

            let out_row = ry.saturating_sub(rad);
            let in_row = (ry + rad + 1).min(rh - 1);
            let p_out = unsafe { scratch.add(out_row * rw + rx).read() };
            let p_in = unsafe { scratch.add(in_row * rw + rx).read() };
            s0 = s0 + (p_in & 0xff) - (p_out & 0xff);
            s1 = s1 + ((p_in >> 8) & 0xff) - ((p_out >> 8) & 0xff);
            s2 = s2 + ((p_in >> 16) & 0xff) - ((p_out >> 16) & 0xff);
        }
    }
    mark_dirty(x, y, rw, rh);
}

pub(crate) fn rounded_rect(info: &BootInfo, x: usize, y: usize, width: usize,
                height: usize, radius: usize, rgb: [u8; 3], alpha: u8) {
    if width == 0 || height == 0 || alpha == 0 || info.pixel_format > 1 { return; }
    let x1 = x.saturating_add(width).min(info.width);
    let y1 = y.saturating_add(height).min(info.height);
    if x >= x1 || y >= y1 { return; }
    let r = radius.min((width - 1) / 2).min((height - 1) / 2) as isize;
    let left = x as isize + r;
    let right = (x + width - 1) as isize - r;
    let top = y as isize + r;
    let bottom = (y + height - 1) as isize - r;
    let r4 = r * 4;
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    let src = pack_rgb(info, rgb);
    let stride = info.width;

    if !bb.is_null() {
        for py in y..y1 {
            let row_off = py * stride;
            let in_mid_y = py as isize >= top && py as isize <= bottom;
            for px in x..x1 {
                if in_mid_y || (px as isize >= left && px as isize <= right) {
                    unsafe {
                        let slot = bb.add(row_off + px);
                        if alpha == 255 {
                            slot.write(src);
                        } else {
                            slot.write(blend_u32(slot.read(), src, alpha));
                        }
                    }
                    continue;
                }
                let nearest_x = (px as isize).clamp(left, right);
                let nearest_y = (py as isize).clamp(top, bottom);
                let dx = (px as isize - nearest_x) * 4;
                let dy = (py as isize - nearest_y) * 4;
                let dist = isqrt_u64((dx * dx + dy * dy) as u64) as isize;
                if dist <= r4 + 2 {
                    let cov = if dist <= r4 - 2 {
                        255u16
                    } else {
                        (((r4 + 2 - dist) * 255) / 4).clamp(0, 255) as u16
                    };
                    let eff = ((alpha as u16 * cov) / 255) as u8;
                    if eff != 0 {
                        unsafe {
                            let slot = bb.add(row_off + px);
                            slot.write(blend_u32(slot.read(), src, eff));
                        }
                    }
                }
            }
        }
        mark_dirty(x, y, x1 - x, y1 - y);
        return;
    }

    for py in y..y1 {
        for px in x..x1 {
            let nearest_x = (px as isize).clamp(left, right);
            let nearest_y = (py as isize).clamp(top, bottom);
            let dx = px as isize - nearest_x;
            let dy = py as isize - nearest_y;
            if dx * dx + dy * dy <= r * r {
                if alpha == 255 { put_pixel(info, px, py, rgb); }
                else { blend_pixel(info, px, py, rgb, alpha); }
            }
        }
    }
}

pub(crate) fn circle(info: &BootInfo, cx: usize, cy: usize, radius: usize,
          rgb: [u8; 3], alpha: u8) {
    let x = cx.saturating_sub(radius);
    let y = cy.saturating_sub(radius);
    rounded_rect(info, x, y, radius * 2 + 1, radius * 2 + 1, radius, rgb, alpha);
}

pub(crate) fn fill_rect(info: &BootInfo, x: usize, y: usize, width: usize, height: usize,
             rgb: [u8; 3]) {
    if info.pixel_format > 1 || width == 0 || height == 0 {
        return;
    }
    let x1 = x.saturating_add(width).min(info.width);
    let y1 = y.saturating_add(height).min(info.height);
    if x >= x1 || y >= y1 { return; }
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    if !bb.is_null() {
        let packed = pack_rgb(info, rgb);
        let stride = info.width;
        for py in y..y1 {
            let row_off = py * stride;
            for px in x..x1 {
                unsafe { bb.add(row_off + px).write(packed); }
            }
        }
        mark_dirty(x, y, x1 - x, y1 - y);
        return;
    }
    let bytes = if info.pixel_format == 1 { [rgb[2], rgb[1], rgb[0]] } else { rgb };
    for py in y..y1 {
        for px in x..x1 {
            let offset = (py * info.stride + px) * 4;
            if offset + 4 > info.framebuffer_size { continue; }
            unsafe {
                let pixel = info.framebuffer.add(offset);
                write_volatile(pixel, bytes[0]);
                write_volatile(pixel.add(1), bytes[1]);
                write_volatile(pixel.add(2), bytes[2]);
            }
        }
    }
}
