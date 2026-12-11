//! AOS Setup: a full-screen installer in the style of Windows Setup.
//!
//! It runs from the live ISO and installs AOS onto the primary-master ATA
//! disk with the same layout as `install.py`: an MBR, a FAT16 EFI system
//! partition holding this loader as `\EFI\BOOT\BOOTX64.EFI`, and the AOS
//! data volume: a FAT16 volume (up to 2 GB, with the cluster size scaled to
//! the space) or, on bigger disks, a FAT32 volume that fills the rest of the disk and receives a copy of the
//! starter files from the seed image.

use super::*;

const PARTITION_START: u32 = 2048;
const VOLUME_SECTORS: u32 = 65536;
const FAT_SECTORS: u32 = 128;
const ROOT_ENTRIES: u32 = 512;
const ROOT_SECTORS: u32 = ROOT_ENTRIES * 32 / 512;
const CLUSTER_SECTORS: u32 = 2;
const DATA_LBA: u32 = 1 + 2 * FAT_SECTORS + ROOT_SECTORS;
const DATA_PARTITION_START: u32 = PARTITION_START + VOLUME_SECTORS;
/// The data volume's root directory, in entries and sectors.
const DATA_ROOT_ENTRIES: u32 = 512;
const DATA_ROOT_SECTORS: u32 = DATA_ROOT_ENTRIES * 32 / 512;
/// FAT16 holds at most 65524 clusters.
const DATA_MAX_CLUSTERS: u32 = 65524;
/// The smallest disk Setup accepts after the system partition: 4 MiB.
const DATA_MIN_SECTORS: u32 = 8192;

/// The data volume's geometry.
struct DataLayout {
    fat32: bool,
    spc: u32,
    reserved: u32,
    fat_sectors: u32,
    volume_sectors: u32,
}

impl DataLayout {
    /// The first data sector, counted from the start of the volume.
    fn data_start(&self) -> u32 {
        self.reserved + 2 * self.fat_sectors + if self.fat32 { 0 } else { DATA_ROOT_SECTORS }
    }
}

/// The data volume's geometry for `available` sectors. Up to 2 GB it is a
/// FAT16 volume whose cluster size scales with the disk (65524 clusters at
/// most). A bigger disk gets one FAT32 volume that fills it, with Windows'
/// usual cluster sizes (4 KiB up to 8 GB, then 8, 16 and 32 KiB).
fn data_layout(available: u32) -> DataLayout {
    if available > 64 * 65000 {
        let spc = if available <= 16_777_216 { 8 } else if available <= 33_554_432 { 16 }
                  else if available <= 67_108_864 { 32 } else { 64 };
        let reserved = 32;
        let guess = available / spc;
        let fat = ((guess + 2) * 4).div_ceil(512);
        let start = reserved + 2 * fat;
        let clusters = available.saturating_sub(start) / spc;
        return DataLayout { fat32: true, spc, reserved, fat_sectors: fat,
                            volume_sectors: start + clusters * spc };
    }
    let spc = [8u32, 16, 32, 64].into_iter()
        .find(|spc| available <= spc * 65000).unwrap_or(64);
    let guess = (available / spc).min(DATA_MAX_CLUSTERS);
    let fat = ((guess + 2) * 2).div_ceil(512);
    let data_lba = 1 + 2 * fat + DATA_ROOT_SECTORS;
    let clusters = (available.saturating_sub(data_lba) / spc).min(DATA_MAX_CLUSTERS);
    DataLayout { fat32: false, spc, reserved: 1, fat_sectors: fat,
                 volume_sectors: data_lba + clusters * spc }
}

/// Copies one folder of the seed volume into the new volume.
fn copy_folder(source: RootInfo, target: RootInfo, from: u32, to: u32, depth: usize) -> bool {
    let mut index = 0;
    let mut content = [0u8; 8192];
    while let Some(file) = file_at_directory(source, from, index) {
        index += 1;
        if file.attributes & 0x10 != 0 {
            if depth >= 2 { continue; }
            let Some(folder) = make_directory(target, to, &file.name) else { return false };
            if !copy_folder(source, target, file.first_cluster, folder, depth + 1) { return false; }
        } else {
            if file.size as usize > content.len() { return false; }
            let length = read_file(source, file, &mut content);
            if length != file.size as usize { return false; }
            let Some(first) = write_chain(target, &content[..length]) else { return false };
            if !add_entry(target, to, &file.name, file.attributes, first, file.size) { return false; }
        }
    }
    true
}

pub(crate) const PAGE_LANGUAGE: u8 = 0;
pub(crate) const PAGE_INSTALL_NOW: u8 = 1;
pub(crate) const PAGE_LICENSE: u8 = 2;
pub(crate) const PAGE_DISK: u8 = 3;
pub(crate) const PAGE_INSTALLING: u8 = 4;
pub(crate) const PAGE_RESTART: u8 = 5;
pub(crate) const PAGE_FAILED: u8 = 6;

const STEPS: [&str; 5] = [
    "Copying AOS files",
    "Getting files ready for installation",
    "Installing features",
    "Installing updates",
    "Finishing up",
];

pub(crate) struct Setup {
    pub(crate) page: u8,
    pub(crate) accepted: bool,
    pub(crate) disk_sectors: Option<u32>,
    pub(crate) disk_has_data: bool,
    pub(crate) step: usize,
    pub(crate) step_percent: u32,
    pub(crate) restart_at: u64,
    pub(crate) seconds_left: u64,
}

/// What the shell should do after Setup handled an input.
#[derive(PartialEq, Eq)]
pub(crate) enum Action { None, Redraw, Close, Install, Restart }

impl Setup {
    pub(crate) fn new() -> Self {
        Setup { page: PAGE_LANGUAGE, accepted: false, disk_sectors: None,
                disk_has_data: false, step: 0, step_percent: 0,
                restart_at: 0, seconds_left: 10 }
    }

    fn scan_disk(&mut self) {
        self.disk_sectors = ata_identify_sectors();
        let mut mbr = [0u8; 512];
        self.disk_has_data = self.disk_sectors.is_some()
            && ata_read_sector_raw(0, &mut mbr) && mbr.iter().any(|&b| b != 0);
    }

    fn disk_fits(&self, info: &BootInfo) -> bool {
        let needed = DATA_PARTITION_START as u64 + DATA_MIN_SECTORS as u64;
        self.disk_sectors.is_some_and(|s| s as u64 >= needed)
            && !info.loader_image.is_null() && !info.seed.is_null()
    }

    fn can_go_next(&self, info: &BootInfo) -> bool {
        match self.page {
            PAGE_LANGUAGE => true,
            PAGE_LICENSE => self.accepted,
            PAGE_DISK => self.disk_fits(info),
            _ => false,
        }
    }

    fn next(&mut self, info: &BootInfo) -> Action {
        if !self.can_go_next(info) { return Action::None; }
        match self.page {
            PAGE_LANGUAGE => self.page = PAGE_INSTALL_NOW,
            PAGE_LICENSE => { self.scan_disk(); self.page = PAGE_DISK; }
            PAGE_DISK => { self.page = PAGE_INSTALLING; return Action::Install; }
            _ => return Action::None,
        }
        Action::Redraw
    }

    pub(crate) fn key(&mut self, info: &BootInfo, scan: u8) -> Action {
        match (self.page, scan) {
            (PAGE_INSTALLING, _) => Action::None,
            (PAGE_RESTART, 0x1c) => Action::Restart,
            (PAGE_FAILED, 0x1c | 0x01) => Action::Close,
            (PAGE_RESTART, _) => Action::None,
            (_, 0x01) => Action::Close,
            (PAGE_INSTALL_NOW, 0x1c) => { self.page = PAGE_LICENSE; Action::Redraw }
            (PAGE_LICENSE, 0x39) => { self.accepted = !self.accepted; Action::Redraw }
            (_, 0x1c) => self.next(info),
            (PAGE_LICENSE | PAGE_DISK, 0x0e) => {
                self.page -= 1;
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    pub(crate) fn click(&mut self, info: &BootInfo, x: usize, y: usize) -> Action {
        let (dx, dy, dw, dh) = dialog_rect(info);
        let inside = |rx: usize, ry: usize, rw: usize, rh: usize|
            x >= rx && x < rx + rw && y >= ry && y < ry + rh;
        // Title-bar close button.
        if inside(dx + dw - 46, dy, 46, 40) {
            return if matches!(self.page, PAGE_INSTALLING | PAGE_RESTART) { Action::None }
                   else { Action::Close };
        }
        let (bx, by, bw, bh) = next_button(info);
        match self.page {
            PAGE_INSTALL_NOW => {
                let (ix, iy, iw, ih) = install_now_button(info);
                if inside(ix, iy, iw, ih) { self.page = PAGE_LICENSE; return Action::Redraw; }
            }
            PAGE_LICENSE if inside(dx + 40, dy + dh - 128, 280, 28) => {
                self.accepted = !self.accepted;
                return Action::Redraw;
            }
            PAGE_RESTART if inside(bx - 20, by, bw + 20, bh) => return Action::Restart,
            PAGE_FAILED if inside(bx, by, bw, bh) => return Action::Close,
            PAGE_LANGUAGE | PAGE_LICENSE | PAGE_DISK if inside(bx, by, bw, bh) => {
                return self.next(info);
            }
            PAGE_LICENSE | PAGE_DISK if inside(bx - 120, by, bw, bh) => {
                self.page -= 1;
                return Action::Redraw;
            }
            _ => {}
        }
        Action::None
    }

    /// Restart countdown; returns Restart when it reaches zero.
    pub(crate) fn tick(&mut self, now: u64) -> Action {
        if self.page != PAGE_RESTART { return Action::None; }
        let left = self.restart_at.saturating_sub(now).div_ceil(100);
        if left == 0 { return Action::Restart; }
        if left != self.seconds_left { self.seconds_left = left; return Action::Redraw; }
        Action::None
    }
}

fn dialog_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    let w = 780.min(info.width - 40);
    let h = 520.min(info.height - 60);
    ((info.width - w) / 2, (info.height - h) / 2, w, h)
}

fn next_button(info: &BootInfo) -> (usize, usize, usize, usize) {
    let (dx, dy, dw, dh) = dialog_rect(info);
    (dx + dw - 136, dy + dh - 56, 104, 34)
}

fn install_now_button(info: &BootInfo) -> (usize, usize, usize, usize) {
    let (dx, dy, dw, dh) = dialog_rect(info);
    (dx + (dw - 220) / 2, dy + dh / 2 + 30, 220, 52)
}

const INK: [u8; 3] = [24, 32, 52];
const MUTED: [u8; 3] = [92, 104, 128];

/// Paints the whole Setup screen: backdrop, then the dialog.
pub(crate) fn render(info: &BootInfo, setup: &Setup) {
    LAST_PAGE.store(255, Ordering::Relaxed);
    backdrop(info, 0, 0, info.width, info.height);
    render_dialog(info, setup);
}

/// The AOS wallpaper (with its giant glass A) behind the glass dialog.
fn backdrop(info: &BootInfo, x: usize, y: usize, w: usize, h: usize) {
    paint_wallpaper_region(info, x, y, w, h);
}

const BRAND: [u8; 3] = [84, 92, 236];
static LAST_PAGE: AtomicU8 = AtomicU8::new(255);

/// How far a rounded corner of radius `r` cuts into the row `row` rows from the edge.
fn corner_inset(r: usize, row: usize) -> usize {
    if row >= r { return 0; }
    let d = (r - row) as u64;
    r - isqrt_u64((r * r) as u64 - d * d + d).min(r as u64) as usize
}

/// A glossy highlight over the top of a rounded shape, fading downwards.
fn gloss(info: &BootInfo, x: usize, y: usize, w: usize, r: usize, rows: usize, strongest: u8) {
    for row in 0..rows {
        let alpha = (strongest as usize * (rows - row) / rows) as u8;
        let inset = corner_inset(r, row);
        if w > 2 * inset { blend_hline(info, x + inset, y + row, w - 2 * inset, [255, 255, 255], alpha); }
    }
}

/// A one-pixel outline of a rounded rectangle, blended over what is there.
fn rim(info: &BootInfo, x: usize, y: usize, w: usize, h: usize, r: usize, rgb: [u8; 3], alpha: u8) {
    if w < 2 * r + 2 || h < 2 * r + 2 { return; }
    blend_hline(info, x + r, y, w - 2 * r, rgb, alpha);
    blend_hline(info, x + r, y + h - 1, w - 2 * r, rgb, alpha);
    for row in r..h - r {
        blend_pixel(info, x, y + row, rgb, alpha);
        blend_pixel(info, x + w - 1, y + row, rgb, alpha);
    }
    for i in 0..=r {
        let j = isqrt_u64((r * r - i * i) as u64) as usize;
        for (a, b) in [(i, j), (j, i)] {
            blend_pixel(info, x + r - a, y + r - b, rgb, alpha);
            blend_pixel(info, x + w - 1 - r + a, y + r - b, rgb, alpha);
            blend_pixel(info, x + r - a, y + h - 1 - r + b, rgb, alpha);
            blend_pixel(info, x + w - 1 - r + a, y + h - 1 - r + b, rgb, alpha);
        }
    }
}

/// A frosted-glass surface: translucent, with a bright top light and a rim.
fn glass_card(info: &BootInfo, x: usize, y: usize, w: usize, h: usize, r: usize, alpha: u8) {
    rounded_rect(info, x, y, w, h, r, [255, 255, 255], alpha);
    gloss(info, x + 1, y + 1, w - 2, r, h / 3, 34);
    rim(info, x, y, w, h, r, [255, 255, 255], 170);
}

fn button(info: &BootInfo, x: usize, y: usize, w: usize, h: usize, label: &str,
          primary: bool, enabled: bool) {
    let r = h / 2;
    let text = match (primary, enabled) {
        (_, false) => [138, 146, 168],
        (true, true) => [255, 255, 255],
        (false, true) => INK,
    };
    match (primary, enabled) {
        (true, true) => {
            rounded_rect(info, x, y + 2, w, h, r, [30, 28, 120], 46);
            rounded_rect(info, x, y, w, h, r, BRAND, 255);
            gloss(info, x + 1, y + 1, w - 2, r, h * 6 / 10, 96);
            rim(info, x, y, w, h, r, [255, 255, 255], 150);
        }
        (_, false) => {
            rounded_rect(info, x, y, w, h, r, [255, 255, 255], 70);
            rim(info, x, y, w, h, r, [255, 255, 255], 90);
        }
        (false, true) => {
            rounded_rect(info, x, y, w, h, r, [255, 255, 255], 150);
            gloss(info, x + 1, y + 1, w - 2, r, h / 2, 50);
            rim(info, x, y, w, h, r, [255, 255, 255], 200);
        }
    }
    let tw = text_width(label, 1);
    draw_text(info, x + (w.saturating_sub(tw)) / 2, y + (h - 18) / 2, label, 1, text);
}

fn checkbox(info: &BootInfo, x: usize, y: usize, checked: bool, label: &str) {
    if checked {
        rounded_rect(info, x, y + 1, 20, 20, 7, BRAND, 255);
        gloss(info, x + 1, y + 2, 18, 7, 9, 90);
        // Tick centred in the 20 px box.
        for step in 0..4 { fill_rect(info, x + 5 + step, y + 11 + step, 2, 2, [255, 255, 255]); }
        for step in 0..7 { fill_rect(info, x + 8 + step, y + 14 - step, 2, 2, [255, 255, 255]); }
    } else {
        rounded_rect(info, x, y + 1, 20, 20, 7, [255, 255, 255], 170);
    }
    rim(info, x, y + 1, 20, 20, 7, [255, 255, 255], 200);
    draw_text(info, x + 30, y + 2, label, 1, INK);
}

fn field(info: &BootInfo, x: usize, y: usize, w: usize, label: &str, value: &str) {
    draw_text(info, x, y, label, 1, INK);
    rounded_rect(info, x + 250, y - 6, w, 32, 12, [255, 255, 255], 165);
    rim(info, x + 250, y - 6, w, 32, 12, [255, 255, 255], 210);
    draw_text(info, x + 266, y, value, 1, INK);
    // Drop-down chevron.
    for step in 0..5 {
        fill_rect(info, x + 250 + w - 28 + step, y + 6 + step, 2, 2, MUTED);
        fill_rect(info, x + 250 + w - 18 - step, y + 6 + step, 2, 2, MUTED);
    }
}

fn format_size(sectors: u32, out: &mut [u8; 24]) -> usize {
    // Sectors to "N.N MB" or "N.N GB".
    let mb10 = sectors as u64 * 512 * 10 / (1024 * 1024);
    let (value, unit): (u64, &[u8]) = if mb10 >= 10240 { (mb10 / 1024, b" GB") }
                                      else { (mb10, b" MB") };
    let mut digits = [0u8; 20];
    let mut n = value / 10;
    let mut len = 0;
    loop { digits[len] = b'0' + (n % 10) as u8; len += 1; n /= 10; if n == 0 { break; } }
    let mut at = 0;
    for i in (0..len).rev() { out[at] = digits[i]; at += 1; }
    out[at] = b'.'; out[at + 1] = b'0' + (value % 10) as u8; at += 2;
    out[at..at + unit.len()].copy_from_slice(unit);
    at + unit.len()
}

fn number(value: u32, out: &mut [u8; 12]) -> &str {
    let mut digits = [0u8; 10];
    let mut n = value;
    let mut len = 0;
    loop { digits[len] = b'0' + (n % 10) as u8; len += 1; n /= 10; if n == 0 { break; } }
    for i in 0..len { out[i] = digits[len - 1 - i]; }
    core::str::from_utf8(&out[..len]).unwrap_or("")
}

/// Paints just the dialog (used for progress updates while installing).
pub(crate) fn render_dialog(info: &BootInfo, setup: &Setup) {
    let (dx, dy, dw, dh) = dialog_rect(info);
    let left = dx + 40;
    let top = dy + 72;
    // While installing, only the progress card changes: it is opaque, so it
    // repaints in place without redoing the glass.
    if setup.page == PAGE_INSTALLING && LAST_PAGE.load(Ordering::Relaxed) == PAGE_INSTALLING {
        installing_card(info, setup, left, top, dw - 80);
        mark_dirty(left, top + 22, dw - 80, INSTALL_CARD_H);
        return;
    }
    LAST_PAGE.store(setup.page, Ordering::Relaxed);
    // Repaint the backdrop under the dialog so repeated repaints never darken
    // it, a soft shadow, then the frosted-glass panel with its light and rim.
    backdrop(info, dx.saturating_sub(40), dy.saturating_sub(30), dw + 80, dh + 90);
    for (grow, alpha) in [(18usize, 6u8), (12, 8), (7, 10), (3, 12)] {
        rounded_rect(info, dx.saturating_sub(grow), (dy + 10).saturating_sub(grow),
                     dw + 2 * grow, dh + 2 * grow, 30 + grow, [10, 8, 50], alpha);
    }
    // Clear the shadow from under the panel, following its rounded corners.
    for row in 0..dh {
        let inset = corner_inset(30, row.min(dh - 1 - row));
        backdrop(info, dx + inset, dy + row, dw - 2 * inset, 1);
    }
    frosted_glass_rounded_rect(info, dx, dy, dw, dh, 30, [238, 242, 255], 150, 10);
    gloss(info, dx + 1, dy + 1, dw - 2, 30, dh * 45 / 100, 44);
    rim(info, dx, dy, dw, dh, 30, [255, 255, 255], 200);
    rim(info, dx + 1, dy + 1, dw - 2, dh - 2, 29, [255, 255, 255], 60);
    // Header: the AOS emblem and name, then a round close button.
    draw_start_emblem(info, dx + 22, dy + 10);
    draw_text(info, dx + 72, dy + 20, "AOS Setup", 1, INK);
    if !matches!(setup.page, PAGE_INSTALLING | PAGE_RESTART) {
        let (cx, cy) = (dx + dw - 36, dy + 30);
        circle(info, cx, cy, 14, [255, 255, 255], 120);
        for step in 0..10 {
            fill_rect(info, cx - 5 + step, cy - 5 + step, 1, 1, INK);
            fill_rect(info, cx + 4 - step, cy - 5 + step, 1, 1, INK);
        }
    }
    match setup.page {
        PAGE_LANGUAGE => {
            draw_start_emblem(info, dx + (dw - 40) / 2, top - 6);
            let title = "Welcome";
            draw_text(info, dx + (dw - text_width(title, 2)) / 2, top + 44, title, 2, INK);
            let fw = 300.min(dw.saturating_sub(330));
            field(info, left + 40, top + 120, fw, "Language to install:", "English (United Kingdom)");
            field(info, left + 40, top + 172, fw, "Time and currency format:", "English (United Kingdom)");
            field(info, left + 40, top + 224, fw, "Keyboard or input method:", "US");
            draw_text(info, left + 40, top + 290,
                      "Enter your language and other preferences and click \"Next\" to continue.", 1, MUTED);
            footer(info, setup, "Next", true);
        }
        PAGE_INSTALL_NOW => {
            draw_start_emblem(info, dx + (dw - 40) / 2, dy + dh / 2 - 120);
            let title = "AOS";
            draw_text(info, dx + (dw - text_width(title, 2)) / 2, dy + dh / 2 - 64, title, 2, INK);
            let sub = "64-bit UEFI operating system";
            draw_text(info, dx + (dw - text_width(sub, 1)) / 2, dy + dh / 2 - 26, sub, 1, MUTED);
            let (ix, iy, iw, ih) = install_now_button(info);
            rounded_rect(info, ix, iy + 3, iw, ih, ih / 2, [30, 28, 120], 50);
            rounded_rect(info, ix, iy, iw, ih, ih / 2, BRAND, 255);
            gloss(info, ix + 1, iy + 1, iw - 2, ih / 2, ih * 6 / 10, 100);
            rim(info, ix, iy, iw, ih, ih / 2, [255, 255, 255], 160);
            let label = "Install now";
            draw_text(info, ix + (iw - text_width(label, 2)) / 2, iy + 10, label, 2, [255, 255, 255]);
            draw_text(info, left, dy + dh - 40, "Copyright (C) Talmeez Ahmad. Free software under the GNU GPL v3.", 1, MUTED);
        }
        PAGE_LICENSE => {
            draw_text(info, left, top - 12, "Applicable notices and license terms", 2, INK);
            glass_card(info, left, top + 32, dw - 80, dh - 250, 18, 150);
            let lines = [
                "AOS",
                "Copyright (C) Talmeez Ahmad",
                "",
                "AOS is free software: you can redistribute it and/or modify it under",
                "the terms of the GNU General Public License as published by the Free",
                "Software Foundation, version 3 of the License.",
                "",
                "AOS is distributed in the hope that it will be useful, but WITHOUT ANY",
                "WARRANTY; without even the implied warranty of MERCHANTABILITY or",
                "FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License.",
            ];
            for (row, line) in lines.iter().enumerate() {
                if top + 46 + row * 22 + 20 > top + 32 + dh - 250 { break; }
                draw_text(info, left + 16, top + 46 + row * 22, line, 1,
                          if row == 0 { INK } else { [60, 70, 92] });
            }
            checkbox(info, left, dy + dh - 126, setup.accepted, "I accept the license terms");
            draw_text(info, left, dy + dh - 92, "Space: tick the box   Backspace: back", 1, MUTED);
            footer(info, setup, "Next", setup.accepted);
        }
        PAGE_DISK => {
            draw_text(info, left, top - 12, "Where do you want to install AOS?", 2, INK);
            let tw = dw - 80;
            glass_card(info, left, top + 32, tw, 160, 18, 150);
            draw_text(info, left + 16, top + 42, "Name", 1, MUTED);
            draw_text(info, left + tw - 360, top + 42, "Total size", 1, MUTED);
            draw_text(info, left + tw - 240, top + 42, "Free space", 1, MUTED);
            draw_text(info, left + tw - 110, top + 42, "Type", 1, MUTED);
            blend_hline(info, left + 14, top + 68, tw - 28, [255, 255, 255], 200);
            if let Some(sectors) = setup.disk_sectors {
                rounded_rect(info, left + 8, top + 74, tw - 16, 34, 12, BRAND, 70);
                rim(info, left + 8, top + 74, tw - 16, 34, 12, [255, 255, 255], 160);
                // A small disk glyph.
                rounded_rect(info, left + 16, top + 82, 22, 18, 3, [110, 120, 140], 255);
                fill_rect(info, left + 19, top + 94, 16, 2, [200, 206, 216]);
                draw_text(info, left + 48, top + 82,
                          if setup.disk_has_data { "Drive 0 (contains data)" }
                          else { "Drive 0 Unallocated Space" }, 1, INK);
                let mut size = [0u8; 24];
                let n = format_size(sectors, &mut size);
                let size = core::str::from_utf8(&size[..n]).unwrap_or("");
                draw_text(info, left + tw - 360, top + 82, size, 1, INK);
                draw_text(info, left + tw - 240, top + 82,
                          if setup.disk_has_data { "0.0 MB" } else { size }, 1, INK);
                draw_text(info, left + tw - 110, top + 82, "Primary", 1, INK);
                if !setup.disk_fits(info) {
                    draw_text(info, left, top + 210,
                              "This drive is too small. AOS needs at least 35 MB.", 1, [178, 40, 40]);
                } else if setup.disk_has_data {
                    draw_text(info, left, top + 210,
                              "Everything on this drive will be erased when AOS is installed.", 1, [178, 40, 40]);
                } else {
                    draw_text(info, left, top + 210,
                              "AOS will create its EFI system and data partitions on this drive.", 1, MUTED);
                }
            } else {
                draw_text(info, left + 16, top + 82, "We couldn't find any drives.", 1, INK);
                draw_text(info, left, top + 210,
                          "Attach an IDE disk to the primary channel, then run Setup again.", 1, [178, 40, 40]);
            }
            footer(info, setup, "Next", setup.disk_fits(info));
        }
        PAGE_INSTALLING => {
            draw_text(info, left, top - 12, "Installing AOS", 2, INK);
            installing_card(info, setup, left, top, dw - 80);
            draw_text(info, left, dy + dh - 70,
                      "AOS will restart when installation finishes.", 1, MUTED);
        }
        PAGE_RESTART => {
            draw_text(info, left, top - 12, "AOS needs to restart to continue", 2, INK);
            let mut text = [0u8; 12];
            let n = number(setup.seconds_left as u32, &mut text);
            draw_text(info, left, top + 40, "Restarting in", 1, INK);
            let x = left + text_width("Restarting in ", 1);
            draw_text(info, x, top + 40, n, 1, INK);
            draw_text(info, x + text_width(n, 1) + text_width(" ", 1), top + 40, "seconds", 1, INK);
            let bw = dw - 80;
            rounded_rect(info, left, top + 74, bw, 10, 5, [255, 255, 255], 150);
            let done = (10 - setup.seconds_left.min(10)) as usize;
            if done > 0 { rounded_rect(info, left, top + 74, (bw * done / 10).max(10), 10, 5, BRAND, 255); }
            draw_text(info, left, top + 110,
                      "AOS was installed. Remove the installation media before AOS starts.", 1, MUTED);
            let (bx, by, bw, bh) = next_button(info);
            button(info, bx - 20, by, bw + 20, bh, "Restart now", true, true);
        }
        _ => {
            draw_text(info, left, top - 12, "AOS couldn't be installed", 2, INK);
            draw_text(info, left, top + 40,
                      "Setup could not write to the selected drive and stopped.", 1, MUTED);
            draw_text(info, left, top + 66, "Check the drive and run Setup again.", 1, MUTED);
            let (bx, by, bw, bh) = next_button(info);
            button(info, bx, by, bw, bh, "Close", true, true);
        }
    }
    mark_dirty(dx.saturating_sub(40), dy.saturating_sub(30), dw + 80, dh + 90);
}

fn footer(info: &BootInfo, setup: &Setup, label: &str, enabled: bool) {
    let (bx, by, bw, bh) = next_button(info);
    if matches!(setup.page, PAGE_LICENSE | PAGE_DISK) {
        button(info, bx - 120, by, bw, bh, "Back", false, true);
    }
    button(info, bx, by, bw, bh, label, true, enabled);
}

const INSTALL_CARD_H: usize = 250;

/// The installation steps and the overall progress, on an opaque card.
fn installing_card(info: &BootInfo, setup: &Setup, left: usize, top: usize, width: usize) {
    let cy = top + 22;
    rounded_rect(info, left, cy, width, INSTALL_CARD_H, 20, [248, 250, 255], 255);
    gloss(info, left + 1, cy + 1, width - 2, 20, 60, 40);
    rim(info, left, cy, width, INSTALL_CARD_H, 20, [255, 255, 255], 255);
    for (index, name) in STEPS.iter().enumerate() {
        let y = cy + 20 + index * 34;
        let colour = if index <= setup.step { INK } else { [150, 156, 176] };
        if index < setup.step {
            for step in 0..5 { fill_rect(info, left + 24 + step, y + 8 + step, 2, 2, [22, 150, 90]); }
            for step in 0..9 { fill_rect(info, left + 28 + step, y + 12 - step, 2, 2, [22, 150, 90]); }
        } else if index == setup.step {
            circle(info, left + 32, y + 10, 5, BRAND, 255);
        }
        draw_text(info, left + 52, y, name, 1, colour);
        if index == setup.step {
            let mut text = [0u8; 12];
            let shown = number(setup.step_percent.min(100), &mut text);
            let x = left + 52 + text_width(name, 1) + 8;
            draw_text(info, x, y, "(", 1, colour);
            let x = x + text_width("(", 1);
            draw_text(info, x, y, shown, 1, colour);
            let x = x + text_width(shown, 1);
            draw_text(info, x, y, "%)", 1, colour);
        }
    }
    // Overall progress.
    let bar_y = cy + INSTALL_CARD_H - 40;
    let bar_w = width - 48;
    let overall = ((setup.step as u32 * 100 + setup.step_percent.min(100)) / STEPS.len() as u32).min(100);
    rounded_rect(info, left + 24, bar_y, bar_w, 12, 6, [214, 220, 240], 255);
    let filled = bar_w * overall as usize / 100;
    if filled > 0 {
        rounded_rect(info, left + 24, bar_y, filled.max(12), 12, 6, BRAND, 255);
        gloss(info, left + 25, bar_y + 1, filled.max(12) - 2, 6, 5, 90);
    }
}

/// Writes the disk. `progress` repaints after each step/percent change. This
/// is the only code that may write the internal disk while running from
/// installation media.
pub(crate) fn install(info: &BootInfo, setup: &mut Setup,
                      progress: &mut dyn FnMut(&Setup)) -> bool {
    set_setup_writing(true);
    let installed = install_disk(info, setup, progress);
    set_setup_writing(false);
    installed
}

fn install_disk(info: &BootInfo, setup: &mut Setup,
                progress: &mut dyn FnMut(&Setup)) -> bool {
    let image = unsafe { core::slice::from_raw_parts(info.loader_image, info.loader_image_size) };
    let clusters = image.len().div_ceil(512 * CLUSTER_SECTORS as usize) as u32;
    let mut last = (usize::MAX, u32::MAX);
    let mut report = |setup: &mut Setup, step: usize, percent: u32| {
        setup.step = step;
        setup.step_percent = percent;
        if (step, percent) != last {
            last = (step, percent);
            progress(setup);
        }
    };
    let write = |lba: u32, sector: &[u8; 512]| ata_write_sector_raw(lba, sector);
    serial_write(b"AOS Setup installing to drive 0\r\n");

    // 1. Copying AOS files: BOOTX64.EFI into its clusters on the ESP.
    report(setup, 0, 0);
    let cluster_lba = |cluster: u32| PARTITION_START + DATA_LBA + (cluster - 2) * CLUSTER_SECTORS;
    let total = clusters * CLUSTER_SECTORS;
    for index in 0..total {
        let mut sector = [0u8; 512];
        let start = index as usize * 512;
        let end = image.len().min(start + 512);
        if end > start { sector[..end - start].copy_from_slice(&image[start..end]); }
        let lba = cluster_lba(4 + index / CLUSTER_SECTORS) + index % CLUSTER_SECTORS;
        if !write(lba, &sector) { return false; }
        report(setup, 0, (index + 1) * 100 / total);
    }

    // 2. Getting files ready: FAT16 boot sector, both FATs, root and folders.
    report(setup, 1, 0);
    let mut boot = [0u8; 512];
    boot[..3].copy_from_slice(b"\xeb\x3c\x90");
    boot[3..11].copy_from_slice(b"AOS     ");
    boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    boot[13] = CLUSTER_SECTORS as u8;
    boot[14..16].copy_from_slice(&1u16.to_le_bytes());
    boot[16] = 2;
    boot[17..19].copy_from_slice(&(ROOT_ENTRIES as u16).to_le_bytes());
    boot[21] = 0xf8;
    boot[22..24].copy_from_slice(&(FAT_SECTORS as u16).to_le_bytes());
    boot[24..28].copy_from_slice(&[63, 0, 255, 0]);
    boot[28..32].copy_from_slice(&PARTITION_START.to_le_bytes());
    boot[32..36].copy_from_slice(&VOLUME_SECTORS.to_le_bytes());
    boot[36] = 0x80;
    boot[38] = 0x29;
    boot[39..43].copy_from_slice(&0xA064_2026u32.to_le_bytes());
    boot[43..54].copy_from_slice(b"AOS EFI    ");
    boot[54..62].copy_from_slice(b"FAT16   ");
    boot[510] = 0x55;
    boot[511] = 0xaa;
    if !write(PARTITION_START, &boot) { return false; }
    for sector_index in 0..FAT_SECTORS {
        let mut fat = [0u8; 512];
        for slot in 0..256u32 {
            let entry = sector_index * 256 + slot;
            let value: u16 = match entry {
                0 => 0xfff8,
                1..=3 => 0xffff,
                e if e >= 4 && e < 4 + clusters => if e + 1 < 4 + clusters { (e + 1) as u16 } else { 0xffff },
                _ => 0,
            };
            fat[slot as usize * 2..slot as usize * 2 + 2].copy_from_slice(&value.to_le_bytes());
        }
        for copy in 0..2 {
            if !write(PARTITION_START + 1 + copy * FAT_SECTORS + sector_index, &fat) { return false; }
        }
        report(setup, 1, (sector_index + 1) * 90 / FAT_SECTORS);
    }
    let entry = |slot: &mut [u8], name: &[u8; 11], attributes: u8, cluster: u16, size: u32| {
        slot[..11].copy_from_slice(name);
        slot[11] = attributes;
        slot[26..28].copy_from_slice(&cluster.to_le_bytes());
        slot[28..32].copy_from_slice(&size.to_le_bytes());
    };
    let root_lba = PARTITION_START + 1 + 2 * FAT_SECTORS;
    for index in 0..ROOT_SECTORS {
        let mut sector = [0u8; 512];
        if index == 0 { entry(&mut sector[..32], b"EFI        ", 0x10, 2, 0); }
        if !write(root_lba + index, &sector) { return false; }
    }
    let mut efi = [0u8; 512];
    entry(&mut efi[..32], b".          ", 0x10, 2, 0);
    entry(&mut efi[32..64], b"..         ", 0x10, 0, 0);
    entry(&mut efi[64..96], b"BOOT       ", 0x10, 3, 0);
    let mut bootdir = [0u8; 512];
    entry(&mut bootdir[..32], b".          ", 0x10, 3, 0);
    entry(&mut bootdir[32..64], b"..         ", 0x10, 2, 0);
    entry(&mut bootdir[64..96], b"BOOTX64 EFI", 0x20, 4, image.len() as u32);
    let empty = [0u8; 512];
    if !write(cluster_lba(2), &efi) || !write(cluster_lba(2) + 1, &empty)
        || !write(cluster_lba(3), &bootdir) || !write(cluster_lba(3) + 1, &empty) {
        return false;
    }
    report(setup, 1, 100);

    // 3. Installing features: the AOS data volume, a FAT16 volume that fills
    //    the rest of the disk, then the starter files copied into it.
    report(setup, 2, 0);
    let disk_sectors = ata_identify_sectors().unwrap_or(0);
    let available = disk_sectors.saturating_sub(DATA_PARTITION_START).max(DATA_MIN_SECTORS);
    let layout = data_layout(available);
    let (spc, fat_sectors, volume_sectors) = (layout.spc, layout.fat_sectors, layout.volume_sectors);
    let clusters = (volume_sectors - layout.data_start()) / spc;
    let mut data_boot = [0u8; 512];
    data_boot[..3].copy_from_slice(b"\xeb\x58\x90");
    data_boot[3..11].copy_from_slice(b"AOS     ");
    data_boot[11..13].copy_from_slice(&512u16.to_le_bytes());
    data_boot[13] = spc as u8;
    data_boot[14..16].copy_from_slice(&(layout.reserved as u16).to_le_bytes());
    data_boot[16] = 2;
    if !layout.fat32 {
        data_boot[17..19].copy_from_slice(&(DATA_ROOT_ENTRIES as u16).to_le_bytes());
        if volume_sectors < 65536 {
            data_boot[19..21].copy_from_slice(&(volume_sectors as u16).to_le_bytes());
        }
    }
    data_boot[21] = 0xf8;
    if !layout.fat32 { data_boot[22..24].copy_from_slice(&(fat_sectors as u16).to_le_bytes()); }
    data_boot[24..28].copy_from_slice(&[63, 0, 255, 0]);
    data_boot[28..32].copy_from_slice(&DATA_PARTITION_START.to_le_bytes());
    data_boot[32..36].copy_from_slice(&volume_sectors.to_le_bytes());
    if layout.fat32 {
        data_boot[36..40].copy_from_slice(&fat_sectors.to_le_bytes());
        data_boot[44..48].copy_from_slice(&2u32.to_le_bytes());   // root directory cluster
        data_boot[48..50].copy_from_slice(&1u16.to_le_bytes());   // FSInfo sector
        data_boot[50..52].copy_from_slice(&6u16.to_le_bytes());   // backup boot sector
        data_boot[64] = 0x80;
        data_boot[66] = 0x29;
        data_boot[67..71].copy_from_slice(&0xA064_2027u32.to_le_bytes());
        data_boot[71..82].copy_from_slice(b"AOS DATA   ");
        data_boot[82..90].copy_from_slice(b"FAT32   ");
    } else {
        data_boot[36] = 0x80;
        data_boot[38] = 0x29;
        data_boot[39..43].copy_from_slice(&0xA064_2027u32.to_le_bytes());
        data_boot[43..54].copy_from_slice(b"AOS DATA   ");
        data_boot[54..62].copy_from_slice(b"FAT16   ");
    }
    data_boot[510] = 0x55;
    data_boot[511] = 0xaa;
    if !write(DATA_PARTITION_START, &data_boot) { return false; }
    if layout.fat32 {
        // FSInfo: free-cluster count (all but the root directory's) and the next free one.
        let mut fsinfo = [0u8; 512];
        fsinfo[..4].copy_from_slice(b"RRaA");
        fsinfo[484..488].copy_from_slice(b"rrAa");
        fsinfo[488..492].copy_from_slice(&(clusters - 1).to_le_bytes());
        fsinfo[492..496].copy_from_slice(&3u32.to_le_bytes());
        fsinfo[510] = 0x55;
        fsinfo[511] = 0xaa;
        if !write(DATA_PARTITION_START + 1, &fsinfo) || !write(DATA_PARTITION_START + 6, &data_boot)
            || !write(DATA_PARTITION_START + 7, &fsinfo) { return false; }
    }
    // Both FATs (entries 0 and 1, plus the root cluster for FAT32) and the root directory.
    let format_sectors = 2 * fat_sectors + if layout.fat32 { spc } else { DATA_ROOT_SECTORS };
    let mut shown = 0;
    for index in 0..format_sectors {
        let mut sector = [0u8; 512];
        if index < 2 * fat_sectors && index % fat_sectors.max(1) == 0 {
            if layout.fat32 {
                sector[..4].copy_from_slice(&0x0fff_fff8u32.to_le_bytes());
                sector[4..8].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
                sector[8..12].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
            } else {
                sector[..4].copy_from_slice(&[0xf8, 0xff, 0xff, 0xff]);
            }
        }
        if !write(DATA_PARTITION_START + layout.reserved + index, &sector) { return false; }
        let percent = (index + 1) * 40 / format_sectors;
        if percent != shown { shown = percent; report(setup, 2, percent); }
    }
    set_seed(info.seed as usize, info.seed_size);
    let Some(source) = read_seed_info() else { return false };
    let data_lba = layout.data_start();
    let target = RootInfo {
        fat_lba: DATA_PARTITION_START + layout.reserved,
        fat_size: fat_sectors,
        fat_count: 2,
        lba: DATA_PARTITION_START + layout.reserved + 2 * fat_sectors,
        sectors: if layout.fat32 { 0 } else { DATA_ROOT_SECTORS },
        data_lba: DATA_PARTITION_START + data_lba,
        volume_end_lba: DATA_PARTITION_START + volume_sectors,
        sectors_per_cluster: spc,
        entries: 0,
        source: SOURCE_DISK,
        fat16: !layout.fat32,
        fat32: layout.fat32,
        root_cluster: if layout.fat32 { 2 } else { 0 },
        info_lba: if layout.fat32 { DATA_PARTITION_START + 1 } else { 0 },
    };
    report(setup, 2, 50);
    if !copy_folder(source, target, 0, 0, 0) { return false; }
    report(setup, 2, 100);

    // 4. Installing updates: read back and verify what was written.
    report(setup, 3, 0);
    let checks = [(PARTITION_START, &boot[..]), (cluster_lba(3), &bootdir[..]),
                  (DATA_PARTITION_START, &data_boot[..])];
    for (lba, expected) in checks {
        let mut back = [0u8; 512];
        if !ata_read_sector_raw(lba, &mut back) || back[..] != expected[..] { return false; }
    }
    report(setup, 3, 50);
    for index in (0..total).step_by(97) {
        let mut back = [0u8; 512];
        let lba = cluster_lba(4 + index / CLUSTER_SECTORS) + index % CLUSTER_SECTORS;
        let start = index as usize * 512;
        let end = image.len().min(start + 512);
        if !ata_read_sector_raw(lba, &mut back) || back[..end - start] != image[start..end] {
            return false;
        }
    }
    report(setup, 3, 100);

    // 5. Finishing up: the partition table, written last so a half-finished
    //    install never looks bootable.
    report(setup, 4, 0);
    let mut mbr = [0u8; 512];
    let mut partition = |slot: usize, kind: u8, start: u32, sectors: u32| {
        let at = 446 + slot * 16;
        mbr[at + 4] = kind;
        mbr[at + 8..at + 12].copy_from_slice(&start.to_le_bytes());
        mbr[at + 12..at + 16].copy_from_slice(&sectors.to_le_bytes());
    };
    partition(0, 0xef, PARTITION_START, VOLUME_SECTORS);
    partition(1, 0x01, DATA_PARTITION_START, volume_sectors);
    mbr[510] = 0x55;
    mbr[511] = 0xaa;
    // Ask the installed system to run the first-boot OOBE.
    mbr[oobe::MARKER_AT..oobe::MARKER_AT + 8].copy_from_slice(oobe::MARKER);
    if !write(0, &mbr) { return false; }
    report(setup, 4, 100);
    serial_write(b"AOS Setup finished installing\r\n");
    true
}
