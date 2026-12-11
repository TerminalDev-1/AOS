//! AOS OOBE: the first-boot setup experience after AOS Setup, in the style
//! of the Windows out-of-box experience. It first installs the device
//! drivers ("Getting devices ready"), then asks for the region, a device
//! name and the user's name, checks for updates, plays the "Hi" screens and
//! stores the answers in SETTINGS.CFG on the data volume.

use super::*;

/// Written by AOS Setup into the (unused under UEFI) MBR boot-code area;
/// cleared when the OOBE finishes.
pub(crate) const MARKER: &[u8; 8] = b"AOSOOBE1";
pub(crate) const MARKER_AT: usize = 0x1a0;

pub(crate) const REGIONS: [&str; 8] = [
    "United Kingdom", "United States", "Canada", "Australia",
    "Ireland", "India", "Pakistan", "Germany",
];

const PAGE_REGION: u8 = 0;
const PAGE_DEVICE: u8 = 1;
const PAGE_USER: u8 = 2;
const PAGE_UPDATES: u8 = 3;
const PAGE_HI: u8 = 4;
const PAGE_DEVICES: u8 = 5;

/// Ticks each driver stays on screen while it installs.
const DRIVER_DWELL: u64 = 240;

// ---------------------------------------------------------------- profile

pub(crate) struct Profile {
    user: [u8; 20],
    user_len: usize,
    device: [u8; 15],
    device_len: usize,
    pub(crate) region: usize,
    pub(crate) role: u8,
    pub(crate) set: bool,
}

/// Account roles. The account the OOBE creates is the device's administrator.
pub(crate) const ROLE_ADMINISTRATOR: u8 = 0;
pub(crate) const ROLE_STANDARD: u8 = 1;

static mut PROFILE: Profile = Profile {
    user: [0; 20], user_len: 0, device: [0; 15], device_len: 0, region: 0,
    role: ROLE_ADMINISTRATOR, set: false,
};

/// Whether the signed-in account may change the system (install updates).
/// The live session, with no account, acts as an administrator.
pub(crate) fn is_admin() -> bool {
    let p = profile();
    !p.set || p.role == ROLE_ADMINISTRATOR
}

pub(crate) fn profile() -> &'static Profile {
    unsafe { &*core::ptr::addr_of!(PROFILE) }
}

impl Profile {
    pub(crate) fn user(&self) -> &str {
        core::str::from_utf8(&self.user[..self.user_len]).unwrap_or("")
    }
    pub(crate) fn device(&self) -> &str {
        core::str::from_utf8(&self.device[..self.device_len]).unwrap_or("")
    }
    pub(crate) fn role_name(&self) -> &'static str {
        if self.role == ROLE_ADMINISTRATOR { "Administrator" } else { "Standard user" }
    }
}

/// "talmeez@aos-pc" style login name for the terminal; "user@aos" without a profile.
pub(crate) fn login(out: &mut [u8; 40]) -> usize {
    let p = profile();
    if !p.set { out[..8].copy_from_slice(b"user@aos"); return 8; }
    let mut n = 0;
    for &b in p.user[..p.user_len].iter().filter(|b| b.is_ascii_alphanumeric()) {
        if n < 20 { out[n] = b.to_ascii_lowercase(); n += 1; }
    }
    if n == 0 { out[..4].copy_from_slice(b"user"); n = 4; }
    out[n] = b'@'; n += 1;
    for &b in &p.device[..p.device_len] { out[n] = b.to_ascii_lowercase(); n += 1; }
    n
}

/// Reads SETTINGS.CFG ("user=", "device=", "region=" lines) if present.
pub(crate) fn load(disk: Option<RootInfo>) {
    let Some(root) = disk else { return };
    let Some(file) = find_file(root, b"SETTINGSCFG") else { return };
    let mut text = [0u8; 256];
    let length = read_file(root, file, &mut text);
    let p = unsafe { &mut *core::ptr::addr_of_mut!(PROFILE) };
    for line in text[..length].split(|&b| b == b'\n') {
        if let Some(value) = line.strip_prefix(b"user=") {
            p.user_len = value.len().min(20);
            p.user[..p.user_len].copy_from_slice(&value[..p.user_len]);
        } else if let Some(value) = line.strip_prefix(b"device=") {
            p.device_len = value.len().min(15);
            p.device[..p.device_len].copy_from_slice(&value[..p.device_len]);
        } else if let Some(value) = line.strip_prefix(b"role=") {
            p.role = if value == b"standard" { ROLE_STANDARD } else { ROLE_ADMINISTRATOR };
        } else if let Some(value) = line.strip_prefix(b"region=") {
            if let Some(index) = REGIONS.iter().position(|r| r.as_bytes() == value) { p.region = index; }
        }
    }
    p.set = p.user_len > 0;
}

fn save(root: RootInfo, oobe: &Oobe) -> bool {
    let mut text = [0u8; 256];
    let mut n = 0;
    for part in [&b"user="[..], &oobe.user[..oobe.user_len], b"\ndevice=",
                 &oobe.device[..oobe.device_len], b"\nregion=",
                 REGIONS[oobe.region].as_bytes(), b"\nrole=administrator\n"] {
        text[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    }
    save_text(root, b"SETTINGSCFG", &text[..n])
}

/// Whether AOS Setup left the first-boot marker on the installed disk.
pub(crate) fn pending() -> bool {
    if USE_RAM_DISK.load(Ordering::Relaxed) { return false; }
    let mut mbr = [0u8; 512];
    ata_read_sector_raw(0, &mut mbr) && &mbr[MARKER_AT..MARKER_AT + 8] == MARKER
}

fn clear_marker() -> bool {
    let mut mbr = [0u8; 512];
    if !ata_read_sector_raw(0, &mut mbr) { return false; }
    mbr[MARKER_AT..MARKER_AT + 8].fill(0);
    ata_write_sector_raw(0, &mbr)
}

// ------------------------------------------------------------------- flow

pub(crate) struct Oobe {
    page: u8,
    region: usize,
    device: [u8; 15],
    device_len: usize,
    user: [u8; 20],
    user_len: usize,
    update_result: u8,
    hi_started: u64,
    last_frame: u64,
    driver_step: usize,
    drivers_found: usize,
    step_started: u64,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Action { None, Redraw, CheckUpdates, InstallDriver(usize), DevicesReady, Finish }

impl Oobe {
    pub(crate) fn new() -> Self {
        let mut device = [0u8; 15];
        device[..6].copy_from_slice(b"AOS-PC");
        let now = TICKS.load(Ordering::Relaxed);
        Oobe { page: PAGE_DEVICES, region: 0, device, device_len: 6, user: [0; 20],
               user_len: 0, update_result: 0, hi_started: now, last_frame: 0,
               driver_step: 0, drivers_found: 0, step_started: now }
    }

    fn can_continue(&self) -> bool {
        match self.page {
            PAGE_DEVICE => self.device_len > 0,
            PAGE_USER => self.user.iter().take(self.user_len).any(|b| *b != b' '),
            _ => true,
        }
    }

    fn advance(&mut self) -> Action {
        if !self.can_continue() { return Action::None; }
        match self.page {
            PAGE_REGION | PAGE_DEVICE => { self.page += 1; Action::Redraw }
            PAGE_USER => {
                while self.user_len > 0 && self.user[self.user_len - 1] == b' ' { self.user_len -= 1; }
                self.page = PAGE_UPDATES;
                self.update_result = update::CHECKING;
                Action::CheckUpdates
            }
            PAGE_UPDATES if self.update_result != update::CHECKING => {
                self.page = PAGE_HI;
                self.hi_started = TICKS.load(Ordering::Relaxed);
                serial_write(b"AOS OOBE greeting\r\n");
                Action::Redraw
            }
            _ => Action::None,
        }
    }

    /// True on the full-screen "Hi" screens, which hide the pointer.
    pub(crate) fn greeting(&self) -> bool { self.page == PAGE_HI || self.page == PAGE_DEVICES }

    /// Called by the kernel after it tried to start driver `index`.
    pub(crate) fn driver_done(&mut self, found: bool) {
        self.driver_step += 1;
        if found { self.drivers_found += 1; }
    }

    pub(crate) fn updates_checked(&mut self, state: u8) {
        self.update_result = state;
    }

    pub(crate) fn key(&mut self, scan: u8, shift: bool) -> Action {
        if self.page == PAGE_HI || self.page == PAGE_DEVICES { return Action::None; }
        match scan {
            0x1c => return self.advance(),
            0x48 if self.page == PAGE_REGION => { self.region = self.region.saturating_sub(1); return Action::Redraw; }
            0x50 if self.page == PAGE_REGION => { self.region = (self.region + 1).min(REGIONS.len() - 1); return Action::Redraw; }
            0x0e => {
                match self.page {
                    PAGE_DEVICE if self.device_len > 0 => self.device_len -= 1,
                    PAGE_USER if self.user_len > 0 => self.user_len -= 1,
                    _ => return Action::None,
                }
                return Action::Redraw;
            }
            _ => {}
        }
        let Some(byte) = scan_to_ascii(scan, shift) else { return Action::None };
        match self.page {
            PAGE_DEVICE => {
                let byte = byte.to_ascii_uppercase();
                if (byte.is_ascii_alphanumeric() || byte == b'-') && self.device_len < 15 {
                    self.device[self.device_len] = byte;
                    self.device_len += 1;
                    return Action::Redraw;
                }
            }
            PAGE_USER => {
                if (byte.is_ascii_alphanumeric() || (byte == b' ' && self.user_len > 0))
                    && self.user_len < 20 {
                    self.user[self.user_len] = byte;
                    self.user_len += 1;
                    return Action::Redraw;
                }
            }
            _ => {}
        }
        Action::None
    }

    pub(crate) fn click(&mut self, info: &BootInfo, x: usize, y: usize) -> Action {
        if self.page == PAGE_HI || self.page == PAGE_DEVICES { return Action::None; }
        let (bx, by, bw, bh) = primary_button(info);
        if x >= bx && x < bx + bw && y >= by && y < by + bh { return self.advance(); }
        if self.page == PAGE_REGION {
            let (lx, ly, lw) = list_origin(info);
            if x >= lx && x < lx + lw && y >= ly && y < ly + REGIONS.len() * 40 {
                self.region = (y - ly) / 40;
                return Action::Redraw;
            }
        }
        Action::None
    }

    /// Drives the "Hi" screens; Finish when they are done.
    pub(crate) fn tick(&mut self, now: u64) -> Action {
        if self.page == PAGE_DEVICES {
            // Install one driver per step; after the last, move on to region.
            if now.wrapping_sub(self.step_started) >= DRIVER_DWELL {
                self.step_started = now;
                if self.driver_step < drivers::INSTALLABLE.len() {
                    return Action::InstallDriver(self.driver_step);
                }
                self.page = PAGE_REGION;
                return Action::DevicesReady;
            }
            if now.wrapping_sub(self.last_frame) >= 4 { self.last_frame = now; return Action::Redraw; }
            return Action::None;
        }
        if self.page != PAGE_HI { return Action::None; }
        if now.wrapping_sub(self.hi_started) >= 700 { return Action::Finish; }
        if now.wrapping_sub(self.last_frame) >= 4 { self.last_frame = now; return Action::Redraw; }
        Action::None
    }

    /// Saves the profile, clears the first-boot marker and applies it.
    pub(crate) fn finish(&self, disk: Option<RootInfo>) -> bool {
        let saved = disk.is_some_and(|root| save(root, self));
        let cleared = clear_marker();
        let p = unsafe { &mut *core::ptr::addr_of_mut!(PROFILE) };
        p.user = self.user;
        p.user_len = self.user_len;
        p.device = self.device;
        p.device_len = self.device_len;
        p.region = self.region;
        p.role = ROLE_ADMINISTRATOR;
        p.set = true;
        serial_write(if saved && cleared { b"AOS OOBE finished\r\n" } else { b"AOS OOBE could not save\r\n" });
        saved && cleared
    }
}

// --------------------------------------------------------------- drawing

fn card_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    let w = 960.min(info.width - 80);
    let h = 580.min(info.height - 80);
    ((info.width - w) / 2, (info.height - h) / 2, w, h)
}

fn content_x(info: &BootInfo) -> usize {
    let (x, _, w, _) = card_rect(info);
    x + w * 2 / 5 + 48
}

fn primary_button(info: &BootInfo) -> (usize, usize, usize, usize) {
    let (x, y, w, h) = card_rect(info);
    (x + w - 168, y + h - 72, 128, 40)
}

fn list_origin(info: &BootInfo) -> (usize, usize, usize) {
    let (x, y, w, _) = card_rect(info);
    let cx = content_x(info);
    (cx, y + 150, x + w - 40 - cx)
}

const INK: [u8; 3] = [26, 32, 48];
const MUTED: [u8; 3] = [92, 102, 124];
const ACCENT: [u8; 3] = [0, 103, 192];

fn text_box(info: &BootInfo, x: usize, y: usize, w: usize, text: &[u8], placeholder: &str) {
    rounded_rect(info, x, y, w, 44, 6, [140, 148, 166], 255);
    rounded_rect(info, x + 1, y + 1, w - 2, 42, 5, [255, 255, 255], 255);
    fill_rect(info, x + 4, y + 41, w - 8, 2, ACCENT);
    let shown = core::str::from_utf8(text).unwrap_or("");
    if text.is_empty() {
        draw_text(info, x + 14, y + 12, placeholder, 1, [150, 156, 170]);
        fill_rect(info, x + 14, y + 11, 2, 22, INK);
    } else {
        draw_text(info, x + 14, y + 12, shown, 1, INK);
        fill_rect(info, x + 15 + text_width(shown, 1), y + 11, 2, 22, INK);
    }
}

fn illustration(info: &BootInfo, page: u8) {
    let (x, y, w, h) = card_rect(info);
    let pw = w * 2 / 5;
    // Soft vertical gradient panel on the left of the card.
    for row in 0..h {
        let t = (row * 255 / h) as u32;
        let rgb = [(92 * (255 - t) + 40 * t) / 255, (88 * (255 - t) + 132 * t) / 255,
                   (224 * (255 - t) + 236 * t) / 255];
        let inset = if row < 16 { 16 - isqrt_u64((256 - (16 - row) * (16 - row)) as u64) as usize } else { 0 };
        let inset = if row + 16 > h { 16 - isqrt_u64((256 - (row + 16 - h) * (row + 16 - h)) as u64) as usize } else { inset };
        fill_rect(info, x + inset, y + row, pw - inset, 1, [rgb[0] as u8, rgb[1] as u8, rgb[2] as u8]);
    }
    let cx = x + pw / 2;
    let cy = y + h / 2;
    const WHITE: [u8; 3] = [255, 255, 255];
    circle(info, cx, cy, 84, WHITE, 40);
    circle(info, cx, cy, 64, WHITE, 60);
    match page {
        PAGE_REGION => { // A globe.
            circle(info, cx, cy, 42, WHITE, 255);
            circle(info, cx, cy, 38, [70, 110, 230], 255);
            fill_rect(info, cx - 38, cy - 2, 76, 4, WHITE);
            fill_rect(info, cx - 2, cy - 38, 4, 76, WHITE);
            for r in [26usize, 14] {
                for a in 0..76 {
                    let dy = a as i64 - 38;
                    let span = r as i64 * isqrt_u64((38 * 38 - dy * dy).max(0) as u64) as i64 / 38;
                    fill_rect(info, (cx as i64 - span) as usize, (cy as i64 + dy) as usize, 2, 1, WHITE);
                    fill_rect(info, (cx as i64 + span - 1) as usize, (cy as i64 + dy) as usize, 2, 1, WHITE);
                }
            }
        }
        PAGE_DEVICE => { // A laptop.
            rounded_rect(info, cx - 48, cy - 34, 96, 62, 6, WHITE, 255);
            rounded_rect(info, cx - 42, cy - 28, 84, 50, 3, [70, 110, 230], 255);
            rounded_rect(info, cx - 62, cy + 30, 124, 10, 4, WHITE, 255);
        }
        PAGE_USER => { // A person.
            circle(info, cx, cy - 22, 20, WHITE, 255);
            rounded_rect(info, cx - 40, cy + 6, 80, 44, 20, WHITE, 255);
        }
        _ => { // Two chasing arrows: updates.
            for dy in -40i64..=40 {
                for dx in -40i64..=40 {
                    let d2 = dx * dx + dy * dy;
                    if d2 < 28 * 28 || d2 > 38 * 38 { continue; }
                    // Gaps around the north-east and south-west diagonals.
                    let diagonal = (dx + dy).abs();
                    if diagonal < 16 && ((dx > 0 && dy < 0) || (dx < 0 && dy > 0)) { continue; }
                    fill_rect(info, (cx as i64 + dx) as usize, (cy as i64 + dy) as usize, 1, 1, WHITE);
                }
            }
            // Arrowheads at the clockwise end of each arc.
            for step in 0..12usize {
                let half = 12 - step;
                fill_rect(info, cx + 22 + step, cy - 33 - half + 6, 1, 2 * half, WHITE);
                fill_rect(info, cx - 23 - step, cy + 27 - half + 6, 1, 2 * half, WHITE);
            }
        }
    }
}

pub(crate) fn render(info: &BootInfo, oobe: &Oobe) {
    if oobe.page == PAGE_HI { return render_hi(info, oobe); }
    if oobe.page == PAGE_DEVICES { return render_devices(info, oobe); }
    paint_wallpaper_region(info, 0, 0, info.width, info.height);
    let (x, y, w, h) = card_rect(info);
    for (grow, alpha) in [(20usize, 12u8), (12, 18), (5, 26)] {
        rounded_rect(info, x.saturating_sub(grow), (y + 8).saturating_sub(grow), w + 2 * grow,
                     h + 2 * grow, 16 + grow, [12, 18, 60], alpha);
    }
    rounded_rect(info, x, y, w, h, 16, [250, 251, 254], 255);
    illustration(info, oobe.page);
    let cx = content_x(info);
    let right = x + w - 40;
    let (title, subtitle) = match oobe.page {
        PAGE_REGION => ("Is this the right country or region?", ""),
        PAGE_DEVICE => ("Let's name your device", "Use up to 15 letters, numbers and hyphens."),
        PAGE_USER => ("Who's going to use this device?", "What name would you like to use?"),
        _ => ("Checking for updates", "AOS asks GitHub for the latest release."),
    };
    draw_text(info, cx, y + 64, title, 2, INK);
    if !subtitle.is_empty() { draw_text(info, cx, y + 106, subtitle, 1, MUTED); }
    match oobe.page {
        PAGE_REGION => {
            let (lx, ly, lw) = list_origin(info);
            for (index, region) in REGIONS.iter().enumerate() {
                let ry = ly + index * 40;
                if index == oobe.region {
                    rounded_rect(info, lx, ry, lw, 36, 6, [222, 234, 250], 255);
                    rounded_rect(info, lx, ry + 9, 3, 18, 1, ACCENT, 255);
                }
                draw_text(info, lx + 18, ry + 8, region, 1, INK);
            }
        }
        PAGE_DEVICE => {
            text_box(info, cx, y + 160, right - cx, &oobe.device[..oobe.device_len], "Device name");
            draw_text(info, cx, y + 222, "Other devices and apps see this name.", 1, MUTED);
        }
        PAGE_USER => {
            text_box(info, cx, y + 160, right - cx, &oobe.user[..oobe.user_len], "Your name");
            draw_text(info, cx, y + 222, "This first account is the device's administrator.", 1, MUTED);
        }
        _ => {
            let (line, colour): (&str, [u8; 3]) = match oobe.update_result {
                update::CHECKING => ("Checking for updates...", INK),
                update::UP_TO_DATE => ("You're up to date.", [16, 124, 16]),
                update::AVAILABLE => ("An update is ready. Install it later from Update.", ACCENT),
                _ => ("Couldn't check for updates right now. You can try later in Update.", [178, 40, 40]),
            };
            draw_text(info, cx, y + 170, line, 1, colour);
        }
    }
    let (bx, by, bw, bh) = primary_button(info);
    let enabled = oobe.can_continue() && !(oobe.page == PAGE_UPDATES && oobe.update_result == update::CHECKING);
    let label = if oobe.page == PAGE_REGION { "Yes" } else { "Next" };
    rounded_rect(info, bx, by, bw, bh, 6, if enabled { ACCENT } else { [210, 214, 222] }, 255);
    draw_text(info, bx + (bw - text_width(label, 1)) / 2, by + 10, label, 1,
              if enabled { [255, 255, 255] } else { [140, 146, 160] });
    mark_dirty(0, 0, info.width, info.height);
}

/// "Hi" / "We're getting things ready" / "Let's start", over a slowly
/// shifting colour, with a ring of dots turning underneath.
fn render_hi(info: &BootInfo, oobe: &Oobe) {
    let now = TICKS.load(Ordering::Relaxed).wrapping_sub(oobe.hi_started);
    let mut greeting = [0u8; 32];
    let message: &str = if now < 230 {
        let name = &oobe.user[..oobe.user_len];
        let first = name.split(|&c| c == b' ').next().unwrap_or(name);
        greeting[..4].copy_from_slice(b"Hi, ");
        greeting[4..4 + first.len()].copy_from_slice(first);
        core::str::from_utf8(&greeting[..4 + first.len()]).unwrap_or("Hi")
    } else if now < 480 {
        "We're getting things ready for you"
    } else {
        "Let's start"
    };
    full_screen(info, now, message, "Don't turn off your PC", "", None);
}

/// "Working on updates": shown while an update finishes after a restart.
/// The Shutting down screen.
pub(crate) fn shutting_down(info: &BootInfo, now: u64) {
    full_screen(info, now, "Shutting down", "", "", None);
}

pub(crate) fn working_on_updates(info: &BootInfo, percent: u32) {
    let mut line = [0u8; 24];
    let mut n = 0;
    let percent = percent.min(100);
    if percent >= 100 { line[..3].copy_from_slice(b"100"); n = 3; } else {
        if percent >= 10 { line[n] = b'0' + (percent / 10) as u8; n += 1; }
        line[n] = b'0' + (percent % 10) as u8;
        n += 1;
    }
    line[n..n + 10].copy_from_slice(b"% complete");
    n += 10;
    let sub = core::str::from_utf8(&line[..n]).unwrap_or("");
    full_screen(info, TICKS.load(Ordering::Relaxed), "Working on updates", sub, "Don't turn off your PC",
                Some(percent));
}

/// "Getting devices ready": the percentage and the driver being installed.
fn render_devices(info: &BootInfo, oobe: &Oobe) {
    let now = TICKS.load(Ordering::Relaxed).wrapping_sub(oobe.hi_started);
    let total = drivers::INSTALLABLE.len();
    let percent = oobe.driver_step * 100 / total;
    let mut line = [0u8; 8];
    let mut n = 0;
    if percent >= 100 { line[..3].copy_from_slice(b"100"); n = 3; }
    else {
        if percent >= 10 { line[n] = b'0' + (percent / 10) as u8; n += 1; }
        line[n] = b'0' + (percent % 10) as u8; n += 1;
    }
    line[n] = b'%'; n += 1;
    let percent_text = core::str::from_utf8(&line[..n]).unwrap_or("");
    let detail: &str = if oobe.driver_step < total { "Installing drivers" } else { "Your devices are ready" };
    full_screen(info, now, "Getting devices ready", percent_text, detail, Some(percent as u32));
}

static mut EMBLEM_INK: [[u8; 4]; 6400] = [[0; 4]; 6400];
static EMBLEM_READY: AtomicBool = AtomicBool::new(false);
/// The emblem is drawn at 2 pixels per unit: 80 x 80 pixels.
const EMBLEM_SIZE: usize = boot_protocol::emblem::UNITS * 2;

/// The AOS emblem (a white A with a blue lightning bolt) for dark screens.
fn draw_emblem(info: &BootInfo, x: usize, y: usize) {
    if !EMBLEM_READY.load(Ordering::Relaxed) {
        for row in 0..EMBLEM_SIZE {
            for col in 0..EMBLEM_SIZE {
                unsafe { EMBLEM_INK[row * EMBLEM_SIZE + col] = boot_protocol::emblem::ink(col, row, 2); }
            }
        }
        EMBLEM_READY.store(true, Ordering::Relaxed);
    }
    for row in 0..EMBLEM_SIZE {
        for col in 0..EMBLEM_SIZE {
            let ink = unsafe { EMBLEM_INK[row * EMBLEM_SIZE + col] };
            for (alpha, colour) in ink.into_iter().zip(
                [[244, 247, 255], [47, 145, 255], [25, 133, 255], [62, 184, 255]]) {
                if alpha != 0 { blend_pixel(info, x + col, y + row, colour, alpha); }
            }
        }
    }
}

/// A full-screen moment over a slowly shifting colour: the AOS emblem, the
/// message, an optional progress bar and a ring of white dots turning
/// underneath, like the boot screen.
static SCREEN_KEY: AtomicU64 = AtomicU64::new(0);

fn full_screen(info: &BootInfo, now: u64, message: &str, sub: &str, detail: &str,
               progress: Option<u32>) {
    // Background drifts between deep indigo, violet and blue, in steps small
    // enough not to show, so the whole screen is only repainted every few frames.
    let palette: [[u32; 3]; 3] = [[38, 30, 120], [92, 36, 140], [20, 70, 160]];
    let phase = (now % 600) as u32;
    let (a, b) = (palette[(phase / 200) as usize], palette[((phase / 200 + 1) % 3) as usize]);
    let t = (phase % 200) * 255 / 200 / 16 * 16;
    let bg = [((a[0] * (255 - t) + b[0] * t) / 255) as u8, ((a[1] * (255 - t) + b[1] * t) / 255) as u8,
              ((a[2] * (255 - t) + b[2] * t) / 255) as u8];
    let top = (info.height / 2).saturating_sub(190).max(16);
    let cy = top + EMBLEM_SIZE + 30;
    let (sx, sy) = (info.width / 2, cy + 172);

    // Everything but the spinner is repainted only when it changed.
    let mut key = 0xcbf2_9ce4_8422_2325u64;
    for &byte in message.as_bytes().iter().chain(sub.as_bytes()).chain(detail.as_bytes())
        .chain(&bg).chain(&progress.unwrap_or(1000).to_le_bytes()) {
        key = (key ^ byte as u64).wrapping_mul(0x100_0000_01b3);
    }
    if SCREEN_KEY.swap(key, Ordering::Relaxed) != key {
        fill_rect(info, 0, 0, info.width, info.height, bg);
        draw_emblem(info, (info.width - EMBLEM_SIZE) / 2, top);
        draw_text(info, (info.width - text_width(message, 2)) / 2, cy, message, 2, [255, 255, 255]);
        draw_text(info, (info.width - text_width(sub, 1)) / 2, cy + 40, sub, 1, [200, 206, 236]);
        if !detail.is_empty() {
            draw_text(info, (info.width - text_width(detail, 1)) / 2, cy + 64, detail, 1, [170, 178, 220]);
        }
        if let Some(percent) = progress {
            let bar_w = 360.min(info.width.saturating_sub(80));
            let bar_x = (info.width - bar_w) / 2;
            let bar_y = cy + 96;
            rounded_rect(info, bar_x, bar_y, bar_w, 8, 4, [255, 255, 255], 55);
            let filled = bar_w * percent.min(100) as usize / 100;
            if filled > 0 { rounded_rect(info, bar_x, bar_y, filled.max(8), 8, 4, [255, 255, 255], 255); }
        }
        mark_dirty(0, 0, info.width, info.height);
    } else {
        fill_rect(info, sx - 40, sy - 40, 80, 80, bg);
        mark_dirty(sx - 40, sy - 40, 80, 80);
    }
    // Spinner: five dots easing round a ring (fixed-point, no floats).
    // Clockwise on screen: bottom, left, top, right.
    const RING: [(i32, i32); 32] = [(0, 30), (-6, 29), (-11, 28), (-17, 25), (-21, 21), (-25, 17), (-28, 11), (-29, 6), (-30, 0), (-29, -6), (-28, -11), (-25, -17), (-21, -21), (-17, -25), (-11, -28), (-6, -29), (0, -30), (6, -29), (11, -28), (17, -25), (21, -21), (25, -17), (28, -11), (29, -6), (30, 0), (29, 6), (28, 11), (25, 17), (21, 21), (17, 25), (11, 28), (6, 29)];
    // Position on the ring over one turn, slow at the bottom and fast over the top.
    const EASE: [u8; 64] = [0,0,1,1,1,2,2,2,3,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,11,11,12,13,13,14,15,15,16,17,17,18,19,19,20,21,21,22,23,23,24,24,25,25,26,26,27,27,28,28,29,29,29,30,30,30,31,31,31,0];
    for dot in 0..5u64 {
        let t = (now / 2 + 64 - dot * 6) % 64;
        let (dx, dy) = RING[EASE[t as usize] as usize];
        circle(info, (sx as i32 + dx) as usize, (sy as i32 + dy) as usize, 4, [255, 255, 255], 255);
    }
    mark_dirty(sx - 40, sy - 40, 80, 80);
}

// ------------------------------------------------------------ regional time

fn is_leap(year: i32) -> bool { (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 }

fn month_days(year: i32, month: i32) -> i32 {
    match month { 1 | 3 | 5 | 7 | 8 | 10 | 12 => 31, 4 | 6 | 9 | 11 => 30,
                  _ => if is_leap(year) { 29 } else { 28 } }
}

/// Days since 1970-01-01 for a calendar date.
fn days_from_civil(year: i32, month: i32, day: i32) -> i64 {
    let y = (if month <= 2 { year - 1 } else { year }) as i64;
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = ((month + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(days: i64) -> (i32, i32, i32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as i32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as i32;
    let year = (yoe + era * 400) as i32 + if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

/// The nth (1-based) Sunday of a month, or the last one with `nth = 0`.
fn sunday(year: i32, month: i32, nth: i32) -> i32 {
    let weekday = |d: i32| (days_from_civil(year, month, d) + 4).rem_euclid(7) as i32; // 0 = Sunday
    if nth == 0 {
        let last = month_days(year, month);
        last - weekday(last)
    } else {
        let first = 1 + (7 - weekday(1)) % 7;
        first + (nth - 1) * 7
    }
}

/// The region's offset from UTC, in minutes, including daylight saving time
/// (the rules in force: the EU, North America and south-east Australia).
fn region_offset_minutes(region: usize, utc_minutes: i64, year: i32) -> i64 {
    // `utc_minutes` counts minutes since the start of the year's day 0 in UTC.
    let at = |month: i32, day: i32, hour: i64| -> i64 {
        (days_from_civil(year, month, day) - days_from_civil(year, 1, 1)) * 1440 + hour * 60
    };
    let eu = || utc_minutes >= at(3, sunday(year, 3, 0), 1) && utc_minutes < at(10, sunday(year, 10, 0), 1);
    match REGION_ZONES[region.min(REGIONS.len() - 1)] {
        Zone::Eu(base) => base * 60 + if eu() { 60 } else { 0 },
        // Second Sunday of March 02:00 local standard to first Sunday of November 02:00 local daylight.
        Zone::Us(base) => {
            let start = at(3, sunday(year, 3, 2), 2) - base * 60;
            let end = at(11, sunday(year, 11, 1), 2) - (base + 1) * 60;
            base * 60 + if utc_minutes >= start && utc_minutes < end { 60 } else { 0 }
        }
        // First Sunday of October 02:00 standard to first Sunday of April 03:00 daylight.
        Zone::Au(base) => {
            let start = at(10, sunday(year, 10, 1), 2) - base * 60;
            let end = at(4, sunday(year, 4, 1), 3) - (base + 1) * 60;
            base * 60 + if utc_minutes >= start || utc_minutes < end { 60 } else { 0 }
        }
        Zone::Fixed(minutes) => minutes,
    }
}

enum Zone { Eu(i64), Us(i64), Au(i64), Fixed(i64) }

/// Time zone of each entry of REGIONS (the most populous zone of the country).
const REGION_ZONES: [Zone; 8] = [
    Zone::Eu(0),          // United Kingdom: GMT / BST
    Zone::Us(-5),         // United States: Eastern
    Zone::Us(-5),         // Canada: Eastern
    Zone::Au(10),         // Australia: Sydney
    Zone::Eu(0),          // Ireland: GMT / IST
    Zone::Fixed(330),     // India: UTC+5:30
    Zone::Fixed(300),     // Pakistan: UTC+5
    Zone::Eu(1),          // Germany: CET / CEST
];

/// Converts the real-time clock's reading (UTC: hour, minute, day, month,
/// two-digit year) into the time in the selected region.
pub(crate) fn local_time(utc: (u8, u8, u8, u8, u8)) -> (u8, u8, u8, u8, u8) {
    let (hour, minute, day, month, yy) = utc;
    let year = 2000 + yy as i32;
    if !(1..=12).contains(&month) || day == 0 || day > 31 { return utc; }
    let today = days_from_civil(year, month as i32, day as i32);
    let in_year = (today - days_from_civil(year, 1, 1)) * 1440 + hour as i64 * 60 + minute as i64;
    let region = if profile().set { profile().region } else { 0 };
    let shifted = today * 1440 + hour as i64 * 60 + minute as i64
        + region_offset_minutes(region, in_year, year);
    let days = shifted.div_euclid(1440);
    let of_day = shifted.rem_euclid(1440);
    let (y, m, d) = civil_from_days(days);
    ((of_day / 60) as u8, (of_day % 60) as u8, d as u8, m as u8, (y - 2000).rem_euclid(100) as u8)
}
