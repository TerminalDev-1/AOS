//! The Welcome sign-in screen. Installed AOS shows it at every boot once the
//! OOBE has created the account: the account's picture, name and role over the
//! dimmed wallpaper, with the name already chosen, so signing in is one press
//! of Sign in (or Enter). A short "Welcome" plays before the desktop.

use super::*;

/// Ticks the "Welcome" moment lasts after Sign in.
const WELCOME_TICKS: u64 = 160;

#[derive(PartialEq, Eq)]
pub(crate) enum Action { None, Redraw, Done }

pub(crate) struct SignIn {
    welcome_started: Option<u64>,
    last_frame: u64,
}

impl SignIn {
    pub(crate) fn new() -> Self { SignIn { welcome_started: None, last_frame: 0 } }

    fn sign_in(&mut self) -> Action {
        if self.welcome_started.is_some() { return Action::None; }
        self.welcome_started = Some(TICKS.load(Ordering::Relaxed));
        serial_write(b"AOS signing in: ");
        serial_write(oobe::profile().user().as_bytes());
        serial_write(b"\r\n");
        Action::Redraw
    }

    pub(crate) fn key(&mut self, scan: u8) -> Action {
        if scan == 0x1c || scan == 0x39 { self.sign_in() } else { Action::None }
    }

    pub(crate) fn click(&mut self, info: &BootInfo, x: usize, y: usize) -> Action {
        let (bx, by, bw, bh) = button_rect(info);
        if x >= bx && x < bx + bw && y >= by && y < by + bh { self.sign_in() } else { Action::None }
    }

    pub(crate) fn tick(&mut self, now: u64) -> Action {
        let Some(started) = self.welcome_started else { return Action::None };
        if now.wrapping_sub(started) >= WELCOME_TICKS {
            serial_write(b"AOS signed in\r\n");
            if drivers::installed(drivers::CLOCK) {
                let (hour, minute, day, month, _) = read_clock();
                let mut line = TextBuf::new();
                line.push(b"AOS local time ").two(hour as u64).push(b":").two(minute as u64)
                    .push(b" on ").two(day as u64).push(b"/").two(month as u64).push(b"\r\n");
                serial_write(line.as_str().as_bytes());
            }
            return Action::Done;
        }
        if now.wrapping_sub(self.last_frame) >= 4 { self.last_frame = now; return Action::Redraw; }
        Action::None
    }

    /// True while the "Welcome" moment plays (no pointer, like Windows).
    pub(crate) fn welcoming(&self) -> bool { self.welcome_started.is_some() }
}

fn centre(info: &BootInfo) -> (usize, usize) {
    (info.width / 2, info.height / 2 - 70)
}

fn button_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    let (cx, cy) = centre(info);
    (cx - 100, cy + 170, 200, 42)
}

/// Wallpaper, dimmed so the account stands out.
fn backdrop(info: &BootInfo, x: usize, y: usize, width: usize, height: usize) {
    paint_wallpaper_region(info, x, y, width, height);
    for row in y..(y + height).min(info.height) {
        blend_hline(info, x, row, width, [12, 14, 40], 120);
    }
}

pub(crate) fn render(info: &BootInfo, signin: &SignIn) {
    backdrop(info, 0, 0, info.width, info.height);
    let profile = oobe::profile();
    let (cx, cy) = centre(info);
    // Account picture: a person on a soft disc.
    circle(info, cx, cy, 76, [255, 255, 255], 40);
    circle(info, cx, cy, 68, [226, 232, 248], 255);
    // Head, then a shoulders shape with a rounded top, clipped to the disc.
    circle(info, cx, cy - 18, 22, [134, 146, 190], 255);
    for row in 0..56usize {
        let dy = 12 + row;
        let disc_half = isqrt_u64((68 * 68 - dy * dy) as u64) as usize;
        let body_half = if row < 22 {
            16 + isqrt_u64((22 * 22 - (22 - row) * (22 - row)) as u64) as usize
        } else { 38 };
        let half = body_half.min(disc_half);
        fill_rect(info, cx - half, cy + dy, 2 * half, 1, [134, 146, 190]);
    }
    let name = profile.user();
    draw_text(info, cx - text_width(name, 2) / 2, cy + 92, name, 2, [255, 255, 255]);
    let role = profile.role_name();
    draw_text(info, cx - text_width(role, 1) / 2, cy + 132, role, 1, [208, 214, 240]);
    // The device, bottom left, as on the Windows sign-in screen.
    let device = profile.device();
    draw_text(info, 32, info.height - 44, device, 1, [208, 214, 240]);
    mark_dirty(0, 0, info.width, info.height);
    render_status(info, signin);
}

/// The Sign in button, or "Welcome" and its dots once signing in.
pub(crate) fn render_status(info: &BootInfo, signin: &SignIn) {
    let (cx, cy) = centre(info);
    let (area_x, area_y, area_w, area_h) = (cx - 130, cy + 164, 260, 96);
    backdrop(info, area_x, area_y, area_w, area_h);
    if let Some(started) = signin.welcome_started {
        let label = "Welcome";
        draw_text(info, cx - text_width(label, 2) / 2, cy + 176, label, 2, [255, 255, 255]);
        // A small turning ring of dots under "Welcome".
        const RING: [(i32, i32); 8] = [(0, 12), (-8, 8), (-12, 0), (-8, -8), (0, -12), (8, -8), (12, 0), (8, 8)];
        let step = (TICKS.load(Ordering::Relaxed).wrapping_sub(started) / 6) as usize;
        for dot in 0..5 {
            let (dx, dy) = RING[(step + 8 - dot) % 8];
            circle(info, (cx as i32 + dx) as usize, (cy as i32 + 236 + dy) as usize, 2,
                   [255, 255, 255], 255 - dot as u8 * 40);
        }
    } else {
        let (bx, by, bw, bh) = button_rect(info);
        rounded_rect(info, bx, by, bw, bh, 8, [255, 255, 255], 70);
        rounded_rect(info, bx + 1, by + 1, bw - 2, bh - 2, 7, [0, 103, 192], 255);
        let label = "Sign in";
        draw_text(info, bx + (bw - text_width(label, 1)) / 2, by + 12, label, 1, [255, 255, 255]);
    }
    mark_dirty(area_x, area_y, area_w, area_h);
}
