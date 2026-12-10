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
pub(crate) const TESTING: u8 = 8;
pub(crate) const TEST_PASSED: u8 = 9;
pub(crate) const TEST_FAILED: u8 = 10;

/// Scratch file the update test writes, reads back and removes.
const TEST_FILE: &[u8; 11] = b"UPDTEST TMP";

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
    test_bytes: u64,
    test_step: &'static str,
    buffer: usize,
    buffer_size: usize,
}

impl Update {
    pub(crate) fn new(buffer: usize, buffer_size: usize) -> Self {
        Update { state: IDLE, latest: [0; 16], latest_len: 0, names: [[b' '; 11]; MAX_FILES],
                 sizes: [0; MAX_FILES], count: 0, percent: 0, test_bytes: 0,
                 test_step: "", buffer, buffer_size }
    }

    fn latest(&self) -> &str {
        core::str::from_utf8(&self.latest[..self.latest_len]).unwrap_or("?")
    }

    /// Fetches and parses the release manifest; None if the bridge or
    /// GitHub can't be reached or the manifest is malformed.
    fn fetch_manifest(&mut self) -> Option<()> {
        let mut manifest = [0u8; 512];
        let length = store_fetch_timeout(b"V\n", &mut manifest, 3000)?;
        let mut lines = manifest[..length].split(|&b| b == b'\n').filter(|l| !l.is_empty());
        let version = lines.next().filter(|v| v.len() <= 16 && parse_version(v).is_some())?;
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
        Some(())
    }

    /// Asks the bridge for the release manifest and compares versions.
    pub(crate) fn check(&mut self) {
        serial_write(b"AOS Update checking GitHub\r\n");
        if self.fetch_manifest().is_none() {
            self.state = OFFLINE;
            serial_write(b"AOS Update service unavailable\r\n");
            return;
        }
        let version = &self.latest[..self.latest_len];
        let newer = parse_version(version) > parse_version(kernel_version().as_bytes());
        self.state = if newer && self.count > 0 { AVAILABLE } else { UP_TO_DATE };
        serial_write(if self.state == AVAILABLE { b"AOS Update available: " }
                     else { b"AOS Update up to date: " });
        let version = &self.latest[..self.latest_len];
        serial_write(version);
        serial_write(b"\r\n");
    }

    /// Downloads one release file into the buffer; returns its size.
    fn download(&mut self, file: usize, done: &mut u64, total: u64,
                progress: &mut dyn FnMut(&Update)) -> Option<usize> {
        let size = self.sizes[file] as usize;
        let name = self.names[file];
        let buffer = unsafe { core::slice::from_raw_parts_mut(self.buffer as *mut u8, self.buffer_size) };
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
            if store_fetch_timeout(&request[..n], &mut buffer[offset..offset + want], 1500) != Some(want) {
                serial_write(b"AOS Update download failed\r\n");
                return None;
            }
            offset += want;
            *done += want as u64;
            self.percent = (*done * 100 / total) as u32;
            progress(self);
        }
        if &name == b"KERNEL  ELF" && buffer.get(..4) != Some(&b"\x7fELF"[..]) { return None; }
        Some(size)
    }

    /// Exercises the whole update path against the published release without
    /// installing anything: fetch the manifest, download and verify every
    /// file, write a scratch copy to the data volume, read it back, compare,
    /// and delete it. The running version is left as it is.
    pub(crate) fn test(&mut self, disk: Option<RootInfo>, progress: &mut dyn FnMut(&Update)) {
        serial_write(b"AOS Update test started\r\n");
        self.state = TESTING;
        self.percent = 0;
        self.test_bytes = 0;
        let fail = |update: &mut Update, step: &'static str| {
            update.state = TEST_FAILED;
            update.test_step = step;
            serial_write(b"AOS Update test failed: ");
            serial_write(step.as_bytes());
            serial_write(b"\r\n");
        };
        self.test_step = "Contacting GitHub";
        progress(self);
        if self.fetch_manifest().is_none() || self.count == 0 {
            return fail(self, "couldn't read the release manifest");
        }
        let Some(root) = disk else { return fail(self, "no data volume") };
        if self.buffer == 0 { return fail(self, "no download buffer") };
        let total: u64 = self.sizes[..self.count].iter().map(|&s| s as u64).sum::<u64>().max(1);
        let mut done = 0u64;
        let half = self.buffer_size / 2;
        for file in 0..self.count {
            self.test_step = "Downloading";
            if (self.sizes[file] as usize) > half {
                return fail(self, "file too large to verify");
            }
            let Some(size) = self.download(file, &mut done, total, progress) else {
                return fail(self, "download failed");
            };
            self.test_step = "Writing and verifying";
            progress(self);
            let buffer = unsafe { core::slice::from_raw_parts_mut(self.buffer as *mut u8, self.buffer_size) };
            let (data, check) = buffer.split_at_mut(half);
            if !save_file(root, TEST_FILE, &data[..size]) {
                return fail(self, "couldn't write the data volume");
            }
            let root = read_root_info().unwrap_or(root);
            let read = find_file(root, TEST_FILE).map(|entry| read_file(root, entry, &mut check[..size]));
            let matches = read == Some(size) && check[..size] == data[..size];
            let removed = delete_file(read_root_info().unwrap_or(root), TEST_FILE);
            if !matches { return fail(self, "read-back didn't match"); }
            if !removed { return fail(self, "couldn't remove the test file"); }
            self.test_bytes += size as u64;
        }
        self.state = TEST_PASSED;
        self.percent = 100;
        serial_write(b"AOS Update test passed\r\n");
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
        for file in 0..self.count {
            let name = self.names[file];
            let Some(size) = self.download(file, &mut done, total, progress) else {
                self.state = FAILED;
                return false;
            };
            let buffer = unsafe { core::slice::from_raw_parts(self.buffer as *const u8, size) };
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
    (x + width - 232, y + 72, 200, 40)
}

/// The secondary "Test update" button, under the main one.
pub(crate) fn test_button_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    let (x, y, width, _) = window_rect(info);
    (x + width - 232, y + 120, 200, 36)
}

/// Whether the buttons accept input (not while a transfer is running).
pub(crate) fn idle(update: &Update) -> bool {
    !matches!(update.state, DOWNLOADING | CHECKING | TESTING)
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
        TESTING => ([0, 103, 192], "Testing the update path...", update.test_step),
        TEST_PASSED => ([16, 124, 16], "Update test passed", "Downloaded, written, read back and removed:"),
        TEST_FAILED => ([178, 40, 40], "Update test failed", update.test_step),
        _ => ([0, 103, 192], "AOS Update", "Get the latest AOS straight from GitHub."),
    };
    // Status glyph: a ring of two arrows, or a tick when up to date.
    circle(info, x + 60, y + 104, 26, ring, 255);
    circle(info, x + 60, y + 104, 19, [248, 250, 255], 255);
    if matches!(update.state, UP_TO_DATE | TEST_PASSED) {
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
    if update.state == TEST_PASSED {
        let mut text = [0u8; 24];
        let kb = (update.test_bytes + 1023) / 1024;
        let mut digits = [0u8; 20];
        let (mut n, mut len) = (kb, 0);
        loop { digits[len] = b'0' + (n % 10) as u8; len += 1; n /= 10; if n == 0 { break; } }
        for i in 0..len { text[i] = digits[len - 1 - i]; }
        text[len..len + 3].copy_from_slice(b" KB");
        let shown = core::str::from_utf8(&text[..len + 3]).unwrap_or("");
        let gap = text_width(" ", 1);
        draw_text(info, x + 104 + text_width(detail, 1) + gap, y + 116, shown, 1, [28, 40, 66]);
        draw_text(info, x + 104, y + 140, "Nothing was installed and the version is unchanged.", 1, [89, 104, 132]);
    }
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
        DOWNLOADING | CHECKING | TESTING => "",
        _ => "Check for updates",
    };
    if !label.is_empty() {
        rounded_rect(info, bx, by, bw, bh, 8, [0, 103, 192], 255);
        draw_text(info, bx + (bw - text_width(label, 1)) / 2, by + 11, label, 1, [255, 255, 255]);
    }
    if idle(update) {
        let (tx, ty, tw, th) = test_button_rect(info);
        rounded_rect(info, tx, ty, tw, th, 8, [0, 103, 192], 255);
        rounded_rect(info, tx + 1, ty + 1, tw - 2, th - 2, 7, [255, 255, 255], 255);
        let label = "Test update";
        draw_text(info, tx + (tw - text_width(label, 1)) / 2, ty + 9, label, 1, [0, 90, 170]);
    }
    if matches!(update.state, DOWNLOADING | TESTING) {
        let bar = width - 136;
        rounded_rect(info, x + 104, y + 160, bar, 8, 4, [220, 226, 236], 255);
        rounded_rect(info, x + 104, y + 160, (bar * update.percent.min(100) as usize / 100).max(8),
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
