//! AOS Update: checks the AOS GitHub repository for a newer release through
//! the host bridge on COM2 and installs it onto the data volume, without
//! rebuilding the system. The loader boots a newer KERNEL.ELF automatically.

use super::*;

pub(crate) const IDLE: u8 = 0;
pub(crate) const CHECKING: u8 = 1;
pub(crate) const UP_TO_DATE: u8 = 2;
pub(crate) const AVAILABLE: u8 = 3;
pub(crate) const DOWNLOADING: u8 = 4;
pub(crate) const RESTART: u8 = 5;
pub(crate) const OFFLINE: u8 = 6;
pub(crate) const FAILED: u8 = 7;

const MAX_FILES: usize = 8;
const CHUNK: usize = 32768;

#[used]
static AOS_VERSION_MARKER: &str = concat!("AOS-KERNEL-VERSION:", env!("CARGO_PKG_VERSION"), "\0");

/// The running kernel's version, read from the marker the loader also checks.
pub(crate) fn kernel_version() -> &'static str {
    let marker = unsafe { core::ptr::read_volatile(&AOS_VERSION_MARKER) };
    let version = marker.get(19..).unwrap_or("?");
    version.split('\0').next().unwrap_or("?")
}

fn parse_version(text: &[u8]) -> Option<(u32, u32, u32)> {
    let mut parts = [0u32; 3];
    let mut index = 0;
    let mut digits = 0;
    for &byte in text {
        match byte {
            b'0'..=b'9' => { parts[index] = parts[index] * 10 + (byte - b'0') as u32; digits += 1; }
            b'.' if index < 2 && digits > 0 => { index += 1; digits = 0; }
            _ => return None,
        }
    }
    (index == 2 && digits > 0).then_some((parts[0], parts[1], parts[2]))
}

pub(crate) struct Update {
    pub(crate) state: u8,
    latest: [u8; 16],
    latest_len: usize,
    names: [[u8; 11]; MAX_FILES],
    sizes: [u32; MAX_FILES],
    count: usize,
    pub(crate) percent: u32,
    buffer: usize,
    buffer_size: usize,
}

impl Update {
    pub(crate) fn new(buffer: usize, buffer_size: usize) -> Self {
        Update { state: IDLE, latest: [0; 16], latest_len: 0, names: [[b' '; 11]; MAX_FILES],
                 sizes: [0; MAX_FILES], count: 0, percent: 0, buffer, buffer_size }
    }

    fn latest(&self) -> &str {
        core::str::from_utf8(&self.latest[..self.latest_len]).unwrap_or("?")
    }

    /// Asks the bridge for the release manifest and compares versions.
    pub(crate) fn check(&mut self) {
        serial_write(b"AOS Update checking GitHub\r\n");
        let mut manifest = [0u8; 512];
        let Some(length) = store_fetch_timeout(b"V\n", &mut manifest, 3000) else {
            self.state = OFFLINE;
            serial_write(b"AOS Update service unavailable\r\n");
            return;
        };
        let mut lines = manifest[..length].split(|&b| b == b'\n').filter(|l| !l.is_empty());
        let Some(version) = lines.next().filter(|v| v.len() <= 16 && parse_version(v).is_some()) else {
            self.state = FAILED;
            return;
        };
        self.latest[..version.len()].copy_from_slice(version);
        self.latest_len = version.len();
        self.count = 0;
        for line in lines {
            if self.count == MAX_FILES { break; }
            let mut fields = line.split(|&b| b == b' ');
            let (Some(name), Some(size)) = (fields.next(), fields.next()) else { continue };
            let Some(short) = short_name(name) else { continue };
            let size = size.iter().try_fold(0u32, |n, &d| d.is_ascii_digit()
                .then(|| n.saturating_mul(10).saturating_add((d - b'0') as u32)));
            let Some(size) = size.filter(|&s| (s as usize) <= self.buffer_size) else { continue };
            self.names[self.count] = short;
            self.sizes[self.count] = size;
            self.count += 1;
        }
        let newer = parse_version(version) > parse_version(kernel_version().as_bytes());
        self.state = if newer && self.count > 0 { AVAILABLE } else { UP_TO_DATE };
        serial_write(if self.state == AVAILABLE { b"AOS Update available: " }
                     else { b"AOS Update up to date: " });
        serial_write(version);
        serial_write(b"\r\n");
    }

    /// Downloads every file in the release and writes it to the data volume.
    pub(crate) fn install(&mut self, disk: Option<RootInfo>,
                          progress: &mut dyn FnMut(&Update)) -> bool {
        let Some(root) = disk else { self.state = FAILED; return false; };
        if self.buffer == 0 { self.state = FAILED; return false; }
        self.state = DOWNLOADING;
        self.percent = 0;
        progress(self);
        let total: u64 = self.sizes[..self.count].iter().map(|&s| s as u64).sum::<u64>().max(1);
        let mut done = 0u64;
        let buffer = unsafe { core::slice::from_raw_parts_mut(self.buffer as *mut u8, self.buffer_size) };
        for file in 0..self.count {
            let size = self.sizes[file] as usize;
            let name = self.names[file];
            let mut request = [0u8; 32];
            let mut offset = 0usize;
            while offset < size {
                // "C<NAME.EXT>,<offset>\n"
                let mut n = 0;
                request[n] = b'C'; n += 1;
                for &byte in long_name(&name).iter().filter(|&&b| b != 0) { request[n] = byte; n += 1; }
                request[n] = b','; n += 1;
                let mut digits = [0u8; 10];
                let mut value = offset;
                let mut len = 0;
                loop { digits[len] = b'0' + (value % 10) as u8; len += 1; value /= 10; if value == 0 { break; } }
                for i in (0..len).rev() { request[n] = digits[i]; n += 1; }
                request[n] = b'\n'; n += 1;
                let want = CHUNK.min(size - offset);
                let got = store_fetch_timeout(&request[..n], &mut buffer[offset..offset + want], 1500);
                match got {
                    Some(length) if length == want => {}
                    _ => {
                        self.state = FAILED;
                        serial_write(b"AOS Update download failed\r\n");
                        return false;
                    }
                }
                offset += want;
                done += want as u64;
                self.percent = (done * 100 / total) as u32;
                progress(self);
            }
            if &name == b"KERNEL  ELF" && &buffer[..4] != b"\x7fELF" {
                self.state = FAILED;
                return false;
            }
            if !save_file(root, &name, &buffer[..size]) {
                self.state = FAILED;
                serial_write(b"AOS Update could not write the data volume\r\n");
                return false;
            }
            serial_write(b"AOS Update installed ");
            serial_write(&name);
            serial_write(b"\r\n");
        }
        self.state = RESTART;
        serial_write(b"AOS Update ready to restart: ");
        serial_write(&self.latest[..self.latest_len]);
        serial_write(b"\r\n");
        true
    }
}

/// "KERNEL.ELF" -> b"KERNEL  ELF" (FAT 8.3), only for safe upper-case names.
fn short_name(name: &[u8]) -> Option<[u8; 11]> {
    let dot = name.iter().position(|&b| b == b'.')?;
    let (base, ext) = (&name[..dot], &name[dot + 1..]);
    if base.is_empty() || base.len() > 8 || ext.is_empty() || ext.len() > 3 { return None; }
    let ok = |b: &u8| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_';
    if !base.iter().all(ok) || !ext.iter().all(ok) { return None; }
    let mut short = [b' '; 11];
    short[..base.len()].copy_from_slice(base);
    short[8..8 + ext.len()].copy_from_slice(ext);
    Some(short)
}

fn long_name(short: &[u8; 11]) -> [u8; 12] {
    let mut out = [0u8; 12];
    let mut n = 0;
    for &b in short[..8].iter().filter(|&&b| b != b' ') { out[n] = b; n += 1; }
    out[n] = b'.'; n += 1;
    for &b in short[8..].iter().filter(|&&b| b != b' ') { out[n] = b; n += 1; }
    out
}

/// Button position inside the Update window, for mouse clicks.
pub(crate) fn button_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    let (x, y, width, _) = window_rect(info);
    (x + width - 232, y + 84, 200, 40)
}

pub(crate) fn render(info: &BootInfo, update: &Update, kernel_source: u32) {
    let (x, y, width, height) = window_rect(info);
    fill_rect(info, x + 1, y + 51, width - 2, height - 62, [248, 250, 255]);
    let (ring, headline, detail): ([u8; 3], &str, &str) = match update.state {
        UP_TO_DATE => ([16, 124, 16], "You're up to date", "Last checked: just now"),
        AVAILABLE => ([0, 103, 192], "Updates available", "Ready to download:"),
        DOWNLOADING => ([0, 103, 192], "Downloading and installing", "Keep AOS running."),
        RESTART => ([196, 120, 0], "Restart required", "Restart AOS to finish installing"),
        OFFLINE => ([178, 40, 40], "Couldn't check for updates",
                    "The update service isn't reachable. Start AOS with run.py."),
        FAILED => ([178, 40, 40], "Update failed", "Nothing was changed. Try again later."),
        CHECKING => ([0, 103, 192], "Checking for updates...", "Contacting GitHub"),
        _ => ([0, 103, 192], "AOS Update", "Get the latest AOS straight from GitHub."),
    };
    // Status glyph: a ring of two arrows, or a tick when up to date.
    circle(info, x + 60, y + 104, 26, ring, 255);
    circle(info, x + 60, y + 104, 19, [248, 250, 255], 255);
    if update.state == UP_TO_DATE {
        fill_rect(info, x + 40, y + 84, 42, 42, [248, 250, 255]);
        circle(info, x + 60, y + 104, 26, ring, 255);
        for step in 0..7 { fill_rect(info, x + 48 + step, y + 104 + step, 3, 3, [255, 255, 255]); }
        for step in 0..13 { fill_rect(info, x + 54 + step, y + 110 - step, 3, 3, [255, 255, 255]); }
    } else {
        fill_rect(info, x + 76, y + 82, 14, 18, [248, 250, 255]);
        fill_rect(info, x + 30, y + 108, 14, 18, [248, 250, 255]);
        for step in 0..6 {
            fill_rect(info, x + 74 - step, y + 92 - step, 2 * step + 2, 2, ring);
            fill_rect(info, x + 40 - step, y + 116 + step, 2 * step + 2, 2, ring);
        }
    }
    draw_text(info, x + 104, y + 82, headline, 2, [28, 40, 66]);
    draw_text(info, x + 104, y + 116, detail, 1, [89, 104, 132]);
    if update.state == AVAILABLE || update.state == RESTART {
        let gap = text_width(" ", 1);
        draw_text(info, x + 104 + text_width(detail, 1) + gap, y + 116, "AOS", 1, [28, 40, 66]);
        draw_text(info, x + 104 + text_width(detail, 1) + gap + text_width("AOS ", 1), y + 116,
                  update.latest(), 1, [28, 40, 66]);
    }
    let (bx, by, bw, bh) = button_rect(info);
    let label = match update.state {
        AVAILABLE => "Download & install",
        RESTART => "Restart now",
        OFFLINE | FAILED => "Try again",
        DOWNLOADING | CHECKING => "",
        _ => "Check for updates",
    };
    if !label.is_empty() {
        rounded_rect(info, bx, by, bw, bh, 8, [0, 103, 192], 255);
        draw_text(info, bx + (bw - text_width(label, 1)) / 2, by + 11, label, 1, [255, 255, 255]);
    }
    if update.state == DOWNLOADING {
        let bar = width - 136;
        rounded_rect(info, x + 104, y + 150, bar, 8, 4, [220, 226, 236], 255);
        rounded_rect(info, x + 104, y + 150, (bar * update.percent.min(100) as usize / 100).max(8),
                     8, 4, [0, 103, 192], 255);
    }
    // Details card.
    let cy = y + 186;
    rounded_rect(info, x + 32, cy, width - 64, 150, 12, [255, 255, 255], 255);
    let rows: [(&str, &str); 4] = [
        ("Current version", kernel_version()),
        ("Running kernel", if kernel_source == 1 { "Installed by AOS Update" } else { "Built into the boot loader" }),
        ("Update source", "github.com/TerminalDev-1/AOS"),
        ("Storage", if USE_RAM_DISK.load(Ordering::Relaxed) { "Live session: install AOS to keep updates" }
                    else { "AOS data volume" }),
    ];
    for (row, (key, value)) in rows.iter().enumerate() {
        let ry = cy + 16 + row * 32;
        draw_text(info, x + 52, ry, key, 1, [89, 104, 132]);
        draw_text(info, x + 232, ry, value, 1, [28, 40, 66]);
        if row < 3 { fill_rect(info, x + 52, ry + 26, width - 104, 1, [234, 238, 244]); }
    }
    mark_dirty(x, y, width, height);
}
