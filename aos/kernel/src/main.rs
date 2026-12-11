#![no_std]
#![no_main]

use boot_protocol::BootInfo;
use core::arch::asm;
use core::ptr::{copy_nonoverlapping, read_unaligned, write_bytes, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, AtomicUsize, Ordering};

mod gfx;
mod adisk;
mod ahci;
mod drivers;
mod esp;
mod io;
mod oobe;
mod power;
mod setup;
mod signin;
mod storage;
mod update;
mod usbtablet;
mod user;
mod write;

use gfx::*;
use io::*;
use storage::*;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    serial_write(b"AOS kernel panic\r\n");
    loop { core::hint::spin_loop(); }
}

static TICKS: AtomicU64 = AtomicU64::new(0);
static SUBTICKS: AtomicU64 = AtomicU64::new(0);
// Where the user dragged the window, relative to its centred home position.
static WINDOW_OFFSET_X: AtomicIsize = AtomicIsize::new(0);
static WINDOW_OFFSET_Y: AtomicIsize = AtomicIsize::new(0);
// The blinking text caret in the Start search box.
static START_CARET: AtomicBool = AtomicBool::new(true);
// System Health figures: CPU busy percentage over the last second (time not
// spent halted), memory in use, and the pointer driver that is running.
static CPU_LOAD: AtomicU64 = AtomicU64::new(0);
static MEMORY_USABLE_PAGES: AtomicU64 = AtomicU64::new(0);
static MEMORY_LOADER_PAGES: AtomicU64 = AtomicU64::new(0);
static FRAMES_USED: AtomicU64 = AtomicU64::new(0);
static POINTER_KIND: AtomicUsize = AtomicUsize::new(0);
static DISK_CHECKED: AtomicBool = AtomicBool::new(false);
static DISK_BYTES: AtomicU64 = AtomicU64::new(0);
static TASKBAR_FOCUS: AtomicU64 = AtomicU64::new(0);
const TASKBAR_TILE: usize = 56;
// The taskbar is centred: the Start button, a divider, then the app tiles.
const TASKBAR_START_WIDTH: usize = 56;
const TASKBAR_GAP: usize = 16;

fn taskbar_start_x(info: &BootInfo) -> usize {
    let group = TASKBAR_START_WIDTH + TASKBAR_GAP + TASKBAR_APPS.len() * TASKBAR_TILE;
    info.width.saturating_sub(group) / 2
}

fn taskbar_apps_x(info: &BootInfo) -> usize {
    taskbar_start_x(info) + TASKBAR_START_WIDTH + TASKBAR_GAP
}
const TASKBAR_BUFFER_HEIGHT: usize = 56;

// Fast RAM compositor buffers (allocated dynamically from UEFI conventional memory).
static BACKBUFFER_PTR: AtomicUsize = AtomicUsize::new(0);
static WALLPAPER_PTR: AtomicUsize = AtomicUsize::new(0);
static BLUR_SCRATCH_PTR: AtomicUsize = AtomicUsize::new(0);
static START_BG_PTR: AtomicUsize = AtomicUsize::new(0);
static COMP_WIDTH: AtomicUsize = AtomicUsize::new(0);
static COMP_HEIGHT: AtomicUsize = AtomicUsize::new(0);

// Dirty bounding box in screen pixels (exclusive max).
static DIRTY_MIN_X: AtomicUsize = AtomicUsize::new(usize::MAX);
static DIRTY_MIN_Y: AtomicUsize = AtomicUsize::new(usize::MAX);
static DIRTY_MAX_X: AtomicUsize = AtomicUsize::new(0);
static DIRTY_MAX_Y: AtomicUsize = AtomicUsize::new(0);

static RAM_DISK_PTR: AtomicUsize = AtomicUsize::new(0);
static RAM_DISK_SIZE: AtomicUsize = AtomicUsize::new(0);
static USE_RAM_DISK: AtomicBool = AtomicBool::new(false);
static WINDOW_VISIBLE: AtomicBool = AtomicBool::new(false);
static WINDOW_MAXIMIZED: AtomicBool = AtomicBool::new(false);
static SHELL_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static START_OPEN: AtomicBool = AtomicBool::new(false);
static START_POWER_OPEN: AtomicBool = AtomicBool::new(false);
const START_BACKING_SIDE: usize = 640;
static START_BACKING_VALID: AtomicBool = AtomicBool::new(false);
const WINDOW_BUTTON_WIDTH: usize = 46;
// Taskbar: Files, Write, Terminal, ADisk and System Health.
const TASKBAR_APPS: [usize; 5] = [0, 7, 3, 5, 2];

fn taskbar_slot_of(app: usize) -> Option<usize> {
    TASKBAR_APPS.iter().position(|&id| id == app)
}

fn taskbar_step(current: usize, delta: isize) -> usize {
    let idx = taskbar_slot_of(current).unwrap_or(0) as isize;
    let next = (idx + delta).clamp(0, (TASKBAR_APPS.len() - 1) as isize) as usize;
    TASKBAR_APPS[next]
}

#[inline]
fn mark_dirty(x: usize, y: usize, w: usize, h: usize) {
    if w == 0 || h == 0 {
        return;
    }
    let cw = COMP_WIDTH.load(Ordering::Relaxed);
    let ch = COMP_HEIGHT.load(Ordering::Relaxed);
    if cw == 0 || ch == 0 || x >= cw || y >= ch {
        return;
    }
    let x1 = x.saturating_add(w).min(cw);
    let y1 = y.saturating_add(h).min(ch);
    if x < DIRTY_MIN_X.load(Ordering::Relaxed) {
        DIRTY_MIN_X.store(x, Ordering::Relaxed);
    }
    if y < DIRTY_MIN_Y.load(Ordering::Relaxed) {
        DIRTY_MIN_Y.store(y, Ordering::Relaxed);
    }
    if x1 > DIRTY_MAX_X.load(Ordering::Relaxed) {
        DIRTY_MAX_X.store(x1, Ordering::Relaxed);
    }
    if y1 > DIRTY_MAX_Y.load(Ordering::Relaxed) {
        DIRTY_MAX_Y.store(y1, Ordering::Relaxed);
    }
}

#[inline]
fn pack_rgb(info: &BootInfo, rgb: [u8; 3]) -> u32 {
    if info.pixel_format == 1 {
        (rgb[2] as u32) | ((rgb[1] as u32) << 8) | ((rgb[0] as u32) << 16)
    } else {
        (rgb[0] as u32) | ((rgb[1] as u32) << 8) | ((rgb[2] as u32) << 16)
    }
}

fn compositor_init(frames: &mut FrameAllocator<'_>, info: &BootInfo) -> bool {
    let pixels = info.width.saturating_mul(info.height);
    if pixels == 0 {
        return false;
    }
    let pages = (pixels * 4).div_ceil(4096);
    let start_pages = (START_BACKING_SIDE * START_BACKING_SIDE * 4).div_ceil(4096);
    let Some(bb) = frames.allocate_contiguous(pages) else { return false; };
    let Some(wp) = frames.allocate_contiguous(pages) else { return false; };
    let Some(blur) = frames.allocate_contiguous(pages) else { return false; };
    let Some(start_bg) = frames.allocate_contiguous(start_pages) else { return false; };

    BACKBUFFER_PTR.store(bb as usize, Ordering::Relaxed);
    WALLPAPER_PTR.store(wp as usize, Ordering::Relaxed);
    BLUR_SCRATCH_PTR.store(blur as usize, Ordering::Relaxed);
    START_BG_PTR.store(start_bg as usize, Ordering::Relaxed);
    COMP_WIDTH.store(info.width, Ordering::Relaxed);
    COMP_HEIGHT.store(info.height, Ordering::Relaxed);

    // Pre-render the smooth purple-blue gradient wallpaper ONCE into cached RAM!
    let w = info.width as i64;
    let h = info.height as i64;
    let wp_ptr = wp as *mut u32;
    for py in 0..info.height {
        let row = py * info.width;
        for px in 0..info.width {
            let colour = wallpaper_colour(w, h, px as i64, py as i64);
            unsafe {
                wp_ptr.add(row + px).write(pack_rgb(info, colour));
            }
        }
    }
    true
}

fn compositor_present(info: &BootInfo, mouse: Option<&Mouse>) {
    let x0 = DIRTY_MIN_X.swap(usize::MAX, Ordering::Relaxed);
    let y0 = DIRTY_MIN_Y.swap(usize::MAX, Ordering::Relaxed);
    let x1 = DIRTY_MAX_X.swap(0, Ordering::Relaxed);
    let y1 = DIRTY_MAX_Y.swap(0, Ordering::Relaxed);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *const u32;
    if bb.is_null() {
        return;
    }
    let width = x1 - x0;
    let copy_bytes = width * 4;
    let comp_w = info.width;
    for row in y0..y1 {
        let src_off = row * comp_w + x0;
        let dst_off = (row * info.stride + x0) * 4;
        if dst_off + copy_bytes > info.framebuffer_size {
            break;
        }
        unsafe {
            copy_nonoverlapping(
                bb.add(src_off) as *const u8,
                info.framebuffer.add(dst_off),
                copy_bytes,
            );
        }
    }
    if let Some(m) = mouse {
        if m.drawn
            && m.x < x1
            && m.x + CURSOR_WIDTH > x0
            && m.y < y1
            && m.y + CURSOR_HEIGHT > y0
        {
            m.blit_cursor(info);
        }
    }
}

const CURSOR_WIDTH: usize = 24;
const CURSOR_HEIGHT: usize = 32;
const CURSOR_PIXELS: usize = CURSOR_WIDTH * CURSOR_HEIGHT;
// A black arrow with a thin white edge and a soft shadow. The outline is the
// white edge; the black body is the outline shrunk by about a pixel.
const CURSOR_OUTLINE: [(i32, i32); 7] =
    [(1, 1), (1, 24), (6, 19), (9, 28), (15, 26), (12, 18), (19, 18)];

#[derive(Clone, Copy)]
struct CursorInk { shadow: u8, outline: u8, interior: u8 }

fn cursor_contains(px: i32, py: i32, shape: &[(i32, i32)],
                   offset_x: i32, offset_y: i32) -> bool {
    let mut inside = false;
    for edge in 0..shape.len() {
        let (ax, ay) = shape[edge];
        let (bx, by) = shape[(edge + 1) % shape.len()];
        let ax = (ax + offset_x) * 4;
        let ay = (ay + offset_y) * 4;
        let bx = (bx + offset_x) * 4;
        let by = (by + offset_y) * 4;
        if (ay > py) != (by > py) {
            let left = (px - ax) * (by - ay);
            let right = (bx - ax) * (py - ay);
            if (by > ay && left < right) || (by < ay && left > right) {
                inside = !inside;
            }
        }
    }
    inside
}

fn cursor_coverage(x: usize, y: usize, shape: &[(i32, i32)],
                   offset_x: i32, offset_y: i32) -> u8 {
    let mut covered = 0u16;
    for sy in 0..4 {
        for sx in 0..4 {
            if cursor_contains((x * 4 + sx) as i32, (y * 4 + sy) as i32,
                               shape, offset_x, offset_y) {
                covered += 1;
            }
        }
    }
    (covered * 255 / 16) as u8
}

/// Coverage of the shape shrunk by 1.25 pixels all round (a sample counts
/// only if the shape also contains the eight points around it).
fn cursor_body_coverage(x: usize, y: usize, shape: &[(i32, i32)]) -> u8 {
    const AROUND: [(i32, i32); 8] = [(5, 0), (-5, 0), (0, 5), (0, -5), (4, 4), (-4, 4), (4, -4), (-4, -4)];
    let mut covered = 0u16;
    for sy in 0..4 {
        for sx in 0..4 {
            let (px, py) = ((x * 4 + sx) as i32, (y * 4 + sy) as i32);
            if cursor_contains(px, py, shape, 0, 0)
                && AROUND.iter().all(|&(dx, dy)| cursor_contains(px + dx, py + dy, shape, 0, 0)) {
                covered += 1;
            }
        }
    }
    (covered * 255 / 16) as u8
}

/// Set while a full-screen moment (the OOBE greeting) hides the pointer.
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

struct Mouse {
    x: usize,
    y: usize,
    packet: [u8; 3],
    index: usize,
    left_down: bool,
    ink: [CursorInk; CURSOR_PIXELS],
    drawn: bool,
}

impl Mouse {
    fn new(info: &BootInfo) -> Self {
        let mut ink = [CursorInk { shadow: 0, outline: 0, interior: 0 }; CURSOR_PIXELS];
        for row in 0..CURSOR_HEIGHT {
            for col in 0..CURSOR_WIDTH {
                ink[row * CURSOR_WIDTH + col] = CursorInk {
                    shadow: cursor_coverage(col, row, &CURSOR_OUTLINE, 1, 2) / 3,
                    outline: cursor_coverage(col, row, &CURSOR_OUTLINE, 0, 0),
                    interior: cursor_body_coverage(col, row, &CURSOR_OUTLINE),
                };
            }
        }
        Self { x: info.width / 2, y: info.height / 2,
               packet: [0; 3], index: 0, left_down: false,
               ink, drawn: false }
    }

    fn erase(&mut self, info: &BootInfo) {
        if !self.drawn { return; }
        let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *const u32;
        if !bb.is_null() {
            let max_w = CURSOR_WIDTH.min(info.width.saturating_sub(self.x));
            let max_h = CURSOR_HEIGHT.min(info.height.saturating_sub(self.y));
            let copy_bytes = max_w * 4;
            for row in 0..max_h {
                let sy = self.y + row;
                let src = sy * info.width + self.x;
                let dst = (sy * info.stride + self.x) * 4;
                if dst + copy_bytes > info.framebuffer_size { break; }
                unsafe {
                    copy_nonoverlapping(
                        bb.add(src) as *const u8,
                        info.framebuffer.add(dst),
                        copy_bytes,
                    );
                }
            }
        }
        self.drawn = false;
    }

    fn blit_cursor(&self, info: &BootInfo) {
        let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *const u32;
        if bb.is_null() { return; }
        let max_w = CURSOR_WIDTH.min(info.width.saturating_sub(self.x));
        let max_h = CURSOR_HEIGHT.min(info.height.saturating_sub(self.y));
        if max_w == 0 || max_h == 0 { return; }
        let mut row_buf = [0u32; CURSOR_WIDTH];
        let (edge, body) = ([255u16; 3], [14u16, 14, 18]);
        for row in 0..max_h {
            let sy = self.y + row;
            let src_row = sy * info.width + self.x;
            for col in 0..max_w {
                let bg = unsafe { bb.add(src_row + col).read() };
                let ink = self.ink[row * CURSOR_WIDTH + col];
                if ink.shadow == 0 && ink.outline == 0 && ink.interior == 0 {
                    row_buf[col] = bg;
                    continue;
                }
                let mut c0 = (bg & 0xff) as u16;
                let mut c1 = ((bg >> 8) & 0xff) as u16;
                let mut c2 = ((bg >> 16) & 0xff) as u16;
                if ink.shadow != 0 {
                    let a = ink.shadow as u16;
                    let inv = 255 - a;
                    c0 = (c0 * inv + 20 * a) / 255;
                    c1 = (c1 * inv + 20 * a) / 255;
                    c2 = (c2 * inv + 20 * a) / 255;
                }
                if ink.outline != 0 {
                    let a = ink.outline as u16;
                    let inv = 255 - a;
                    c0 = (c0 * inv + edge[0] * a) / 255;
                    c1 = (c1 * inv + edge[1] * a) / 255;
                    c2 = (c2 * inv + edge[2] * a) / 255;
                }
                if ink.interior != 0 {
                    let a = ink.interior as u16;
                    let inv = 255 - a;
                    c0 = (c0 * inv + body[0] * a) / 255;
                    c1 = (c1 * inv + body[1] * a) / 255;
                    c2 = (c2 * inv + body[2] * a) / 255;
                }
                row_buf[col] = (c0 as u32) | ((c1 as u32) << 8) | ((c2 as u32) << 16);
            }
            let dst = (sy * info.stride + self.x) * 4;
            let copy_bytes = max_w * 4;
            if dst + copy_bytes > info.framebuffer_size { break; }
            unsafe {
                copy_nonoverlapping(
                    row_buf.as_ptr() as *const u8,
                    info.framebuffer.add(dst),
                    copy_bytes,
                );
            }
        }
    }

    fn draw(&mut self, info: &BootInfo) {
        if self.drawn || CURSOR_HIDDEN.load(Ordering::Relaxed) { return; }
        self.drawn = true;
        self.blit_cursor(info);
    }

    fn packet_byte(&mut self, byte: u8, info: &BootInfo) -> bool {
        if self.index == 0 && byte & 0x08 == 0 { return false; }
        self.packet[self.index] = byte;
        self.index += 1;
        if self.index != 3 { return false; }
        self.index = 0;
        if self.packet[0] & 0xc0 == 0 {
            self.erase(info);
            // PS/2 deltas are nine-bit signed values, with signs in the header.
            let dx = self.packet[1] as isize - ((self.packet[0] & 0x10) as isize * 16);
            let dy = self.packet[2] as isize - ((self.packet[0] & 0x20) as isize * 8);
            self.x = self.x.saturating_add_signed(dx).min(info.width.saturating_sub(1));
            self.y = self.y.saturating_add_signed(-dy).min(info.height.saturating_sub(1));
            self.draw(info);
        }
        let pressed = self.packet[0] & 1 != 0;
        let click = pressed && !self.left_down;
        self.left_down = pressed;
        click
    }

    fn absolute_event(&mut self, info: &BootInfo) -> bool {
        // Coordinates scaled to 0..range by the device: USB tablet or vmmouse.
        let (pressed, x, y, range) = if usbtablet::active() {
            let Some((pressed, x, y)) = usbtablet::report() else { return false };
            (pressed, x, y, 32768)
        } else {
            if !vmmouse_pending() { return false; }
            let [buttons, x, y, _] = vmport(39, 4);
            (buttons & 0x20 != 0, x, y, 65536)
        };
        self.erase(info);
        self.x = (x.min(range - 1) as usize * info.width / range as usize).min(info.width - 1);
        self.y = (y.min(range - 1) as usize * info.height / range as usize).min(info.height - 1);
        self.draw(info);
        let click = pressed && !self.left_down;
        self.left_down = pressed;
        click
    }
}

// QEMU's VMware-compatible pointer provides coordinates without a host grab.
// Protocol: https://github.com/qemu/qemu/blob/v9.2.0/hw/i386/vmmouse.c
// Preserve RBX, which LLVM reserves in some compilation modes.
fn vmport(command: u32, value: u32) -> [u32; 4] {
    let mut a = 0x564d5868u32;
    let mut b = value;
    let mut c = command;
    let mut d = 0x5658u32;
    unsafe {
        asm!("push rbx", "mov ebx, esi", "in eax, dx", "mov esi, ebx", "pop rbx",
             inout("eax") a, inout("esi") b, inout("ecx") c, inout("edx") d,
             lateout("edi") _);
    }
    [a, b, c, d]
}

fn vmmouse_enable() -> bool {
    if vmport(10, !0x564d5868)[1] != 0x564d5868 { return false; }
    vmport(41, 0x45414552); // Read device ID and enable its event queue.
    if vmport(40, 0)[0] != 1 || vmport(39, 1)[0] != 0x3442554a {
        vmport(41, 0xf5);
        return false;
    }
    vmport(41, 0x53424152); // Absolute coordinates.
    true
}

/// The absolute pointer driver: QEMU's USB tablet when there is one (its
/// pointer-mode switch happens on QEMU's main thread), otherwise vmmouse.
fn absolute_pointer_enable(tablet_pages: (u64, u64)) -> bool {
    if usbtablet::enable(tablet_pages.0, tablet_pages.1) {
        serial_write(b"AOS USB tablet found\r\n");
        return true;
    }
    vmmouse_enable()
}

fn absolute_pointer_pending() -> bool {
    if usbtablet::active() { usbtablet::pending() } else { vmmouse_pending() }
}

fn vmmouse_pending() -> bool {
    let status = vmport(40, 0)[0];
    status >> 16 == 0 && status & 0xffff >= 4
}

core::arch::global_asm!(r#"
.global aos_timer_isr
aos_timer_isr:
    push rax
    push rbx
    push rcx
    push rdx
    push rsi
    push rdi
    push rbp
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15
    mov r15, rsp
    mov rdi, [r15 + 128]
    and rsp, -16
    call aos_timer_tick
    mov rsp, r15
    test al, al
    jnz aos_user_abort
    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rbp
    pop rdi
    pop rsi
    pop rdx
    pop rcx
    pop rbx
    pop rax
    iretq
"#);

// Any legacy PIC line other than the timer is masked; this handler only
// exists so a spurious interrupt returns harmlessly instead of faulting.
core::arch::global_asm!(r#"
.global aos_wake_isr
aos_wake_isr:
    push rax
    mov al, 0x20
    out 0xa0, al
    out 0x20, al
    pop rax
    iretq
"#);

unsafe extern "C" {
    fn aos_timer_isr();
    fn aos_wake_isr();
}

#[unsafe(no_mangle)]
extern "sysv64" fn aos_timer_tick(interrupted_cs: u64) -> u8 {
    // The PIT runs at 1000 Hz so a halted CPU wakes every millisecond to
    // poll the keyboard and mouse; TICKS still counts 100 per second.
    outb(0x20, 0x20);
    if SUBTICKS.fetch_add(1, Ordering::Relaxed) % 10 != 9 { return 0; }
    let now = TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    user::timer_expired(now, interrupted_cs) as u8
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    flags: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

#[repr(C, packed)]
struct IdtPointer {
    limit: u16,
    base: u64,
}

#[unsafe(no_mangle)]
pub extern "sysv64" fn kernel_main(info_ptr: *const BootInfo) -> ! {
    unsafe { asm!("cli") };
    let info = unsafe { &*info_ptr };
    serial_init();
    // A loader one protocol version older (installed before this kernel) still
    // boots it: it just has no ACPI pointer, so Shut Down falls back to the
    // emulator ports until AOS Update replaces the loader.
    if info.version != boot_protocol::BOOT_INFO_VERSION
        && info.version + 1 != boot_protocol::BOOT_INFO_VERSION {
        serial_write(b"AOS boot protocol mismatch\r\n");
        loop { core::hint::spin_loop(); }
    }
    RAM_DISK_PTR.store(info.ramdisk as usize, Ordering::Relaxed);
    RAM_DISK_SIZE.store(info.ramdisk_size, Ordering::Relaxed);
    serial_write(b"AOS kernel entered after ExitBootServices\r\n");
    serial_write(b"Memory map bytes: 0x");
    serial_hex(info.memory_map_size as u64);
    serial_write(b"\r\n");

    record_memory(info);
    let mut frames = FrameAllocator::new(info);
    let page_tables = install_identity_paging(&mut frames);
    if let Some(root) = page_tables {
        serial_write(b"Own page tables at 0x");
        serial_hex(root);
        serial_write(b"\r\n");
    } else {
        serial_write(b"Cannot allocate page tables\r\n");
    }
    let interrupt_table = install_timer(&mut frames);
    if interrupt_table.is_some() {
        serial_write(b"PIT timer interrupts enabled\r\n");
        while TICKS.load(Ordering::Relaxed) < 5 {
            core::hint::spin_loop();
        }
        serial_write(b"PIT timer ticks confirmed\r\n");
    }
    power::init();
    let user_runtime = match (page_tables, interrupt_table) {
        (Some(pml4), Some(idt)) => user::Runtime::install(&mut frames, pml4, idt),
        _ => None,
    };
    if let Some(runtime) = user_runtime.as_ref() {
        serial_write(b"Ring 3 runtime installed\r\n");
        serial_write(b"Ring 3 separate page tables at 0x");
        serial_hex(runtime.page_tables());
        serial_write(b"\r\n");
    }
    // SATA disks on most PCs sit behind an AHCI controller, which hides
    // the legacy IDE ports: use it when there is one.
    let ahci_pages = (frames.allocate().unwrap_or(0), frames.allocate().unwrap_or(0));
    ahci::enable(ahci_pages.0, ahci_pages.1);
    let mut probe = [0u8; 512];
    if info.install_media != 0 && info.ramdisk_size >= 512 {
        // Started from a USB stick or disc: a live session from RAM. The
        // internal disk, even one with AOS on it, is left alone until the
        // user runs Install AOS.
        USE_RAM_DISK.store(true, Ordering::Relaxed);
        lock_disk_writes();
        serial_write(b"AOS started from installation media: the internal disk is left alone\r\n");
        serial_write(b"AOS using writable RAM disk from boot media\r\n");
    } else if !ata_read_sector_raw(0, &mut probe) && info.ramdisk_size >= 512 {
        USE_RAM_DISK.store(true, Ordering::Relaxed);
        serial_write(b"AOS using writable RAM disk from boot media\r\n");
    }
    let mut disk = read_root_info();
    if disk.is_none() && !USE_RAM_DISK.load(Ordering::Relaxed) && info.ramdisk_size >= 512 {
        // A blank or foreign disk: run live from RAM so Setup can install onto it.
        USE_RAM_DISK.store(true, Ordering::Relaxed);
        serial_write(b"AOS using writable RAM disk from boot media\r\n");
        disk = read_root_info();
    }
    oobe::load(disk);
    drivers::load(disk, oobe::pending());
    serial_write(b"AOS kernel version ");
    serial_write(update::kernel_version().as_bytes());
    serial_write(match info.kernel_source {
        1 => b" (installed by AOS Update)\r\n",
        2 => b" (test update)\r\n",
        _ => b" (built into loader)\r\n",
    });
    if disk.is_some() {
        if USE_RAM_DISK.load(Ordering::Relaxed) {
            serial_write(b"AOS data volume found in RAM\r\n");
        } else {
            serial_write(if ahci::active() { b"AOS data volume found on SATA (AHCI)\r\n" }
                         else { b"AOS data volume found on IDE\r\n" });
        }
    } else {
        serial_write(b"AOS data volume unavailable\r\n");
    }

    if compositor_init(&mut frames, info) {
        serial_write(b"RAM compositor and cached wallpaper initialized\r\n");
    } else {
        serial_write(b"RAM compositor allocation failed\r\n");
    }

    // QEMU/EDK2 keeps the linear framebuffer mapping live after the handoff.
    // A page-table manager must map it explicitly before replacing that map.
    render_desktop(info, disk);
    compositor_present(info, None);
    serial_write(b"Framebuffer painted by kernel\r\n");
    // Installable drivers start only once first setup has installed them.
    let mut mouse_ready = drivers::installed(drivers::PS2_MOUSE) && ps2_enable_mouse();
    if mouse_ready { serial_write(b"PS/2 mouse enabled\r\n"); }
    let tablet_pages = (frames.allocate().unwrap_or(0), frames.allocate().unwrap_or(0));
    let mut absolute_mouse = mouse_ready && drivers::installed(drivers::ABSOLUTE_POINTER)
        && absolute_pointer_enable(tablet_pages);
    if absolute_mouse { serial_write(b"QEMU absolute mouse enabled\r\n"); }
    note_pointer(mouse_ready, absolute_mouse);
    if drivers::installed(drivers::BRIDGE) { bridge_serial_init(); }
    let mut mouse = Mouse::new(info);
    if mouse_ready { mouse.draw(info); }
    let mut selected = 0usize;
    let mut active = 0usize;
    let mut file_selection = 0usize;
    let mut current_directory = 0u32;
    let mut directory_stack = [0u32; 8];
    let mut directory_depth = 0usize;
    let mut opened_file: Option<FileEntry> = None;
    let mut file_buffer = [0u8; 4096];
    let mut write_buffer = [0u8; 4096];
    let mut write_length = disk.and_then(|root| find_file(root, b"DOCUMENTTXT")
        .map(|file| read_file(root, file, &mut write_buffer))).unwrap_or(0);
    let mut write_cursor = write_length;
    let mut terminal_line = [0u8; 64];
    let mut terminal_length = 0usize;
    let mut terminal_last = [0u8; 64];
    let mut terminal_last_length = 0usize;
    let mut terminal_output = [0u8; 2048];
    let mut terminal_output_length = 0usize;
    let mut preview = [0u8; 32];
    for part in [&b"AOS "[..], update::running_label(&mut preview).as_bytes(),
                 b" x86_64 UEFI  -  Type 'help' or 'neofetch'\n"] {
        terminal_append(&mut terminal_output, &mut terminal_output_length, part);
    }
    let mut ctrl = false;
    let mut shift = false;
    let mut window_drag: Option<(isize, isize)> = None;
    let mut window_moved = false;
    let mut drag_redraw = false;
    let mut caret_tick = 0u64;
    let mut health_tick = 0u64;
    let mut meter_tick = 0u64;
    let mut meter_start = rdtsc();
    let mut halted_cycles = 0u64;
    let mut write_dirty = false;
    let mut write_modified = false;
    const UPDATE_PAGES: usize = 256;
    let update_buffer = frames.allocate_contiguous(UPDATE_PAGES).unwrap_or(0) as usize;
    let mut aos_update = update::Update::new(update_buffer, UPDATE_PAGES * 4096);
    let mut aos_setup = setup::Setup::new();
    let mut setup_open = false;
    let mut aos_oobe = oobe::Oobe::new();
    let mut oobe_open = oobe::pending();
    // After an update the boot loader may still be the older one: finish
    // the update by installing the release's loader ("Working on updates").
    if info.kernel_source == 1 && !oobe_open && !USE_RAM_DISK.load(Ordering::Relaxed)
        && drivers::installed(drivers::BRIDGE) {
        aos_update.finish_loader(info, &mut |percent| {
            oobe::working_on_updates(info, percent);
            compositor_present(info, None);
        });
    }
    // Installed AOS with an account: sign in first.
    let mut aos_signin = signin::SignIn::new();
    let mut signin_open = !oobe_open && oobe::profile().set
        && !USE_RAM_DISK.load(Ordering::Relaxed);
    let mut show_update_after_signin = false;
    if signin_open {
        serial_write(b"AOS sign-in screen\r\n");
        signin::render(info, &aos_signin);
        compositor_present(info, None);
    }
    if oobe_open {
        serial_write(b"AOS OOBE started\r\n");
        CURSOR_HIDDEN.store(true, Ordering::Relaxed);
        oobe::render(info, &aos_oobe);
        compositor_present(info, None);
    }
    let mut start_query = [0u8; 32];
    let mut start_query_length = 0usize;
    let mut start_selection = 0usize;
    let mut last_frame = TICKS.load(Ordering::Relaxed);
    let mut last_clock_check = last_frame;
    let mut clock_minute = if drivers::installed(drivers::CLOCK) { read_clock().1 } else { 0 };
    macro_rules! redraw_current_window {
        () => {{
            paint_wallpaper(info);
            render_window(info, active, disk, file_selection, current_directory);
            match active {
                0 => if let Some(file) = opened_file {
                    render_file_view(info, file,
                        &file_buffer[..(file.size as usize).min(file_buffer.len())]);
                },
                7 => write::render(info, &write_buffer[..write_length], write_cursor, write_modified),
                5 => adisk::render(info),
                3 => render_terminal(info, &terminal_output[..terminal_output_length],
                                     &terminal_line[..terminal_length]),
                8 => update::render(info, &aos_update, info.kernel_source),
                _ => {}
            }
            render_taskbar(info, selected);
        }};
    }
    macro_rules! close_setup {
        () => {{
            setup_open = false;
            serial_write(b"AOS Setup closed\r\n");
            redraw_shell!();
        }};
    }
    macro_rules! setup_action {
        ($action:expr) => {{
            match $action {
                setup::Action::Redraw => setup::render_dialog(info, &aos_setup),
                setup::Action::Close => close_setup!(),
                setup::Action::Restart => system_restart(),
                setup::Action::Install => {
                    setup::render_dialog(info, &aos_setup);
                    let ok = setup::install(info, &mut aos_setup, &mut |state| {
                        setup::render_dialog(info, state);
                        compositor_present(info, None);
                    });
                    aos_setup.page = if ok { setup::PAGE_RESTART } else { setup::PAGE_FAILED };
                    aos_setup.restart_at = TICKS.load(Ordering::Relaxed) + 1000;
                    aos_setup.seconds_left = 10;
                    if !ok { serial_write(b"AOS Setup failed\r\n"); }
                    setup::render_dialog(info, &aos_setup);
                }
                setup::Action::None => {}
            }
        }};
    }
    macro_rules! oobe_action {
        ($action:expr) => {{
            match $action {
                oobe::Action::Redraw => {
                    CURSOR_HIDDEN.store(aos_oobe.greeting(), Ordering::Relaxed);
                    oobe::render(info, &aos_oobe);
                }
                oobe::Action::CheckUpdates => {
                    oobe::render(info, &aos_oobe);
                    compositor_present(info, None);
                    aos_update.check();
                    aos_oobe.updates_checked(aos_update.state);
                    oobe::render(info, &aos_oobe);
                }
                oobe::Action::InstallDriver(index) => {
                    let (bit, name, _) = drivers::INSTALLABLE[index];
                    let found = match bit {
                        drivers::PS2_MOUSE => {
                            mouse_ready = ps2_enable_mouse();
                            note_pointer(mouse_ready, absolute_mouse);
                            mouse_ready
                        }
                        drivers::ABSOLUTE_POINTER => {
                            absolute_mouse = mouse_ready && absolute_pointer_enable(tablet_pages);
                            note_pointer(mouse_ready, absolute_mouse);
                            absolute_mouse
                        }
                        drivers::BRIDGE => {
                            let present = drivers::bridge_present();
                            if present { bridge_serial_init(); }
                            present
                        }
                        _ => drivers::clock_present(),
                    };
                    if found { drivers::mark_installed(bit); }
                    serial_write(if found { b"AOS driver installed: " } else { b"AOS driver skipped, no device: " });
                    serial_write(name.as_bytes());
                    serial_write(b"\r\n");
                    aos_oobe.driver_done(found);
                    oobe::render(info, &aos_oobe);
                }
                oobe::Action::DevicesReady => {
                    let saved = disk.is_some_and(drivers::save);
                    disk = read_root_info();
                    serial_write(if saved { b"AOS devices ready\r\n" } else { b"AOS devices ready, driver list not saved\r\n" });
                    CURSOR_HIDDEN.store(false, Ordering::Relaxed);
                    oobe::render(info, &aos_oobe);
                }
                oobe::Action::Finish => {
                    CURSOR_HIDDEN.store(false, Ordering::Relaxed);
                    aos_oobe.finish(disk);
                    disk = read_root_info();
                    oobe_open = false;
                    WINDOW_VISIBLE.store(true, Ordering::Relaxed);
                    redraw_shell!();
                }
                oobe::Action::None => {}
            }
        }};
    }
    macro_rules! write_command {
        ($command:expr) => {{
            match $command {
                write::SAVE => {
                    let saved = disk.is_some_and(|root| save_text(root, b"DOCUMENTTXT",
                        &write_buffer[..write_length]));
                    if saved {
                        disk = read_root_info();
                        write_modified = false;
                        serial_write(b"AOS Write saved DOCUMENT.TXT\r\n");
                    } else {
                        serial_write(b"AOS Write save failed\r\n");
                    }
                }
                write::NEW => {
                    write_length = 0;
                    write_cursor = 0;
                    write_modified = false;
                }
                _ => {
                    write_length = disk.and_then(|root| find_file(root, b"DOCUMENTTXT")
                        .map(|file| read_file(root, file, &mut write_buffer))).unwrap_or(0);
                    write_cursor = write_length;
                    write_modified = false;
                }
            }
            write::render(info, &write_buffer[..write_length], write_cursor, write_modified);
        }};
    }
    macro_rules! update_test {
        () => {{
            if update::idle(&aos_update) {
                aos_update.test(disk, &mut |state| {
                    update::render(info, state, info.kernel_source);
                    compositor_present(info, None);
                });
                disk = read_root_info();
                update::render(info, &aos_update, info.kernel_source);
            }
        }};
    }
    macro_rules! update_action {
        () => {{
            match aos_update.state {
                update::RESTART | update::TEST_RESTART => system_restart(),
                update::AVAILABLE => {
                    let installed = aos_update.install(disk, &mut |state| {
                        update::render(info, state, info.kernel_source);
                        compositor_present(info, None);
                    });
                    if installed { disk = read_root_info(); }
                }
                update::DOWNLOADING | update::CHECKING | update::TESTING => {}
                _ => {
                    aos_update.state = update::CHECKING;
                    update::render(info, &aos_update, info.kernel_source);
                    compositor_present(info, None);
                    aos_update.check();
                }
            }
            update::render(info, &aos_update, info.kernel_source);
        }};
    }
    macro_rules! redraw_shell {
        () => {{
            START_BACKING_VALID.store(false, Ordering::Relaxed);
            if WINDOW_VISIBLE.load(Ordering::Relaxed) {
                redraw_current_window!();
            } else {
                paint_wallpaper(info);
                render_taskbar(info, selected);
            }
        }};
    }
    macro_rules! activate_application {
        ($app:expr) => {{ if $app == 9 {
            START_OPEN.store(false, Ordering::Relaxed);
            START_POWER_OPEN.store(false, Ordering::Relaxed);
            aos_setup = setup::Setup::new();
            setup_open = true;
            setup::render(info, &aos_setup);
            serial_write(b"AOS Setup opened\r\n");
        } else {
            selected = $app;
            active = selected;
            opened_file = None;
            START_OPEN.store(false, Ordering::Relaxed);
            START_POWER_OPEN.store(false, Ordering::Relaxed);
            WINDOW_VISIBLE.store(true, Ordering::Relaxed);
            redraw_current_window!();
        } }};
    }
    if info.kernel_source == 2 && !oobe_open {
        // The loader booted a test update: pull it out and show the result.
        aos_update.finish_test(disk);
        disk = read_root_info();
        if signin_open {
            show_update_after_signin = true;
        } else {
            mouse.erase(info);
            activate_application!(8);
            mouse.draw(info);
        }
    }
    macro_rules! signin_action {
        ($action:expr) => {{
            match $action {
                signin::Action::Redraw => {
                    CURSOR_HIDDEN.store(aos_signin.welcoming(), Ordering::Relaxed);
                    signin::render_status(info, &aos_signin);
                }
                signin::Action::Done => {
                    CURSOR_HIDDEN.store(false, Ordering::Relaxed);
                    signin_open = false;
                    if show_update_after_signin {
                        activate_application!(8);
                    } else {
                        redraw_shell!();
                    }
                }
                signin::Action::None => {}
            }
        }};
    }
    loop {
        compositor_present(info, if mouse_ready { Some(&mouse) } else { None });
        let controller_status = inb(0x64);
        let controller_input = controller_status & 1 != 0;
        if controller_input || (absolute_mouse && absolute_pointer_pending()) {
            let scan = if controller_input { inb(0x60) } else { 0 };
            if !controller_input || controller_status & 0x20 != 0 {
                let click = mouse_ready && if absolute_mouse {
                    mouse.absolute_event(info)
                } else { mouse.packet_byte(scan, info) };
                if let Some((grab_x, grab_y)) = window_drag {
                    if !mouse.left_down {
                        window_drag = None;
                        if window_moved { serial_write(b"AOS window moved\r\n"); }
                    } else {
                        let before = window_rect(info);
                        move_window_to(info, mouse.x as isize - grab_x, mouse.y as isize - grab_y);
                        if window_rect(info) != before {
                            window_moved = true;
                            drag_redraw = true;
                        }
                    }
                }
                if click && signin_open {
                    mouse.erase(info);
                    let action = aos_signin.click(info, mouse.x, mouse.y);
                    signin_action!(action);
                    mouse.draw(info);
                    continue;
                }
                if click && oobe_open {
                    mouse.erase(info);
                    let action = aos_oobe.click(info, mouse.x, mouse.y);
                    oobe_action!(action);
                    mouse.draw(info);
                    continue;
                }
                if click && setup_open {
                    mouse.erase(info);
                    let action = aos_setup.click(info, mouse.x, mouse.y);
                    setup_action!(action);
                    mouse.draw(info);
                    continue;
                }
                if click && WINDOW_VISIBLE.load(Ordering::Relaxed) && active == 7
                    && !START_OPEN.load(Ordering::Relaxed) {
                    if let Some(command) = write::toolbar_hit(info, mouse.x, mouse.y) {
                        mouse.erase(info);
                        write_command!(command);
                        mouse.draw(info);
                        continue;
                    }
                }
                if click && WINDOW_VISIBLE.load(Ordering::Relaxed) && active == 8
                    && !START_OPEN.load(Ordering::Relaxed) {
                    let (bx, by, bw, bh) = update::button_rect(info);
                    if mouse.x >= bx && mouse.x < bx + bw && mouse.y >= by && mouse.y < by + bh {
                        mouse.erase(info);
                        update_action!();
                        mouse.draw(info);
                        continue;
                    }
                    let (tx, ty, tw, th) = update::test_button_rect(info);
                    if mouse.x >= tx && mouse.x < tx + tw && mouse.y >= ty && mouse.y < ty + th {
                        mouse.erase(info);
                        update_test!();
                        mouse.draw(info);
                        continue;
                    }
                }
                if click {
                    let taskbar_y = info.height - TASKBAR_BUFFER_HEIGHT;
                    let start_x = taskbar_start_x(info);
                    if mouse.y >= taskbar_y && mouse.x >= start_x
                        && mouse.x < start_x + TASKBAR_START_WIDTH {
                        let open = !START_OPEN.load(Ordering::Relaxed);
                        START_OPEN.store(open, Ordering::Relaxed);
                        START_CARET.store(true, Ordering::Relaxed);
                        caret_tick = TICKS.load(Ordering::Relaxed);
                        START_POWER_OPEN.store(false, Ordering::Relaxed);
                        start_query_length = 0;
                        start_selection = 0;
                        mouse.erase(info);
                        redraw_shell!();
                        if open { render_start_menu(info, &[], 0); }
                        mouse.draw(info);
                        serial_write(if open { b"AOS Start menu opened\r\n" }
                                     else { b"AOS Start menu closed\r\n" });
                        continue;
                    }
                    if START_OPEN.load(Ordering::Relaxed) {
                        let (sx, sy, sw, sh) = start_menu_rect(info);
                        let mut app = None;
                        if mouse.x >= sx && mouse.x < sx + sw
                            && mouse.y >= sy && mouse.y < sy + sh {
                            // Native Power popover inside Start menu
                            if START_POWER_OPEN.load(Ordering::Relaxed) {
                                let px = sx + sw - 196;
                                let py = sy + sh - 154;
                                if mouse.x >= px && mouse.x < px + 180
                                    && mouse.y >= py + 8 && mouse.y < py + 44 {
                                    system_power_off(info);
                                } else if mouse.x >= px && mouse.x < px + 180
                                    && mouse.y >= py + 48 && mouse.y < py + 84 {
                                    system_restart();
                                } else {
                                    START_POWER_OPEN.store(false, Ordering::Relaxed);
                                    mouse.erase(info);
                                    render_start_menu(info, &start_query[..start_query_length], start_selection);
                                    mouse.draw(info);
                                    continue;
                                }
                            }
                            if mouse.y >= sy + sh - 58 && mouse.x >= sx + sw - 160 {
                                let pop = !START_POWER_OPEN.load(Ordering::Relaxed);
                                START_POWER_OPEN.store(pop, Ordering::Relaxed);
                                mouse.erase(info);
                                render_start_menu(info, &start_query[..start_query_length], start_selection);
                                mouse.draw(info);
                                serial_write(if pop { b"AOS Start power menu opened\r\n" }
                                             else { b"AOS Start power menu closed\r\n" });
                                continue;
                            } else if mouse.x < sx + 306 && mouse.y >= sy + 112
                                && mouse.y < sy + 112 + START_APPS.len() * 48 {
                                app = start_app_at(&start_query[..start_query_length],
                                                    (mouse.y - sy - 112) / 48);
                            } else if mouse.x >= sx + 330 && mouse.x < sx + 514
                                && mouse.y >= sy + 150 && mouse.y < sy + 150 + 3 * 106 {
                                let col = (mouse.x - sx - 330) / 96;
                                let row = (mouse.y - sy - 150) / 106;
                                if col < 2 && row < 3 { app = Some(START_PINS[row * 2 + col]); }
                            }
                            if let Some(app) = app {
                                mouse.erase(info);
                                activate_application!(app);
                                mouse.draw(info);
                                serial_write(b"AOS Start launched: ");
                                serial_write(LABELS[app].as_bytes());
                                serial_write(b"\r\n");
                            }
                        } else {
                            START_OPEN.store(false, Ordering::Relaxed);
                            START_POWER_OPEN.store(false, Ordering::Relaxed);
                            mouse.erase(info);
                            redraw_shell!();
                            mouse.draw(info);
                            serial_write(b"AOS Start menu dismissed\r\n");
                        }
                        continue;
                    }
                    let (wx, wy, ww, _) = window_rect(info);
                    let controls_x = wx + ww - 8 - 3 * WINDOW_BUTTON_WIDTH;
                    if WINDOW_VISIBLE.load(Ordering::Relaxed)
                        && mouse.y >= wy && mouse.y < wy + 48
                        && mouse.x >= controls_x && mouse.x < wx + ww - 8 {
                        let control = (mouse.x - controls_x) / WINDOW_BUTTON_WIDTH;
                        mouse.erase(info);
                        if control == 1 {
                            let maximized = !WINDOW_MAXIMIZED.load(Ordering::Relaxed);
                            WINDOW_MAXIMIZED.store(maximized, Ordering::Relaxed);
                            redraw_current_window!();
                            serial_write(if maximized { b"AOS window maximized\r\n" }
                                         else { b"AOS window restored\r\n" });
                        } else {
                            WINDOW_VISIBLE.store(false, Ordering::Relaxed);
                            if control == 2 { opened_file = None; }
                            paint_wallpaper(info);
                            render_taskbar(info, selected);
                            serial_write(if control == 0 { b"AOS window minimized\r\n" }
                                         else { b"AOS window closed\r\n" });
                        }
                        mouse.draw(info);
                        continue;
                    }
                    // Drag the window by its title bar.
                    if WINDOW_VISIBLE.load(Ordering::Relaxed) && !WINDOW_MAXIMIZED.load(Ordering::Relaxed)
                        && mouse.y >= wy && mouse.y < wy + 48
                        && mouse.x >= wx && mouse.x < controls_x {
                        window_drag = Some((mouse.x as isize - wx as isize,
                                            mouse.y as isize - wy as isize));
                        window_moved = false;
                        continue;
                    }
                    if mouse.y >= taskbar_y
                        && mouse.x >= taskbar_apps_x(info)
                        && mouse.x < taskbar_apps_x(info) + TASKBAR_APPS.len() * TASKBAR_TILE
                    {
                        let tile = (mouse.x - taskbar_apps_x(info)) / TASKBAR_TILE;
                        let app_id = TASKBAR_APPS[tile];
                        mouse.erase(info);
                        if app_id == active && WINDOW_VISIBLE.load(Ordering::Relaxed) {
                            WINDOW_VISIBLE.store(false, Ordering::Relaxed);
                            paint_wallpaper(info);
                            render_taskbar(info, selected);
                            serial_write(b"AOS taskbar minimized window\r\n");
                        } else {
                            activate_application!(app_id);
                        }
                        mouse.draw(info);
                        serial_write(b"Mouse taskbar application: ");
                        serial_hex(active as u64);
                        serial_write(b"\r\n");
                    } else if WINDOW_VISIBLE.load(Ordering::Relaxed) && active == 0 {
                        let (window_x, wy, window_w, wh) = window_rect(info);
                        // The listing sits right of the navigation pane; an
                        // opened text file uses the whole window.
                        let side = if opened_file.is_some() { 0 } else { files_sidebar_width(window_w) };
                        let (wx, ww) = (window_x + side, window_w - side);
                        let in_toolbar = mouse.y >= wy + 60 && mouse.y < wy + 88;
                        let (folders, folder_count) = files_root_folders(disk);
                        let sidebar_row = if side > 0 && mouse.x >= window_x + 12 && mouse.x < wx - 8
                            && mouse.y >= wy + 94 && mouse.y < wy + 94 + folder_count as usize * 28 {
                            Some((mouse.y - (wy + 94)) / 28)
                        } else { None };
                        let ((new_x, new_w), (del_x, del_w)) = files_buttons(wx, ww);
                        if side > 0 && mouse.x >= window_x + 12 && mouse.x < wx - 8
                            && mouse.y >= wy + 62 && mouse.y < wy + 92 {
                            directory_depth = 0;
                            current_directory = 0;
                            file_selection = 0;
                            files_home();
                            render_file_listing(info, disk, file_selection, current_directory);
                            serial_write(b"AOS Files opened Home\r\n");
                        } else if let Some(row) = sidebar_row {
                            let folder = folders[row];
                            directory_stack[0] = 0;
                            directory_depth = 1;
                            current_directory = folder.first_cluster;
                            file_selection = 0;
                            files_home();
                            files_enter(&folder.name);
                            render_file_listing(info, disk, file_selection, current_directory);
                            serial_write(b"AOS folder opened\r\n");
                        } else if in_toolbar && opened_file.is_none() && mouse.x >= new_x && mouse.x < new_x + new_w {
                            if let Some(root) = disk {
                                match files_new_folder(root, current_directory) {
                                    Some(index) => {
                                        file_selection = index;
                                        files_note_set(NOTE_CREATED, current_directory, file_selection);
                                        serial_write(b"AOS folder created\r\n");
                                    }
                                    None => files_note_set(NOTE_FAILED, current_directory, file_selection),
                                }
                                render_file_listing(info, disk, file_selection, current_directory);
                            }
                        } else if in_toolbar && opened_file.is_none() && mouse.x >= del_x && mouse.x < del_x + del_w {
                            if let Some(root) = disk {
                                files_delete(root, current_directory, &mut file_selection);
                                render_file_listing(info, disk, file_selection, current_directory);
                            }
                        } else if in_toolbar && mouse.x >= wx + 22 && mouse.x < wx + 94 {
                            if opened_file.take().is_some() {
                                render_file_listing(info, disk, file_selection, current_directory);
                            } else if directory_depth > 0 {
                                directory_depth -= 1;
                                files_leave();
                                current_directory = directory_stack[directory_depth];
                                file_selection = 0;
                                render_file_listing(info, disk, file_selection, current_directory);
                            }
                        } else if opened_file.is_none()
                            && mouse.x >= wx + 22 && mouse.x < wx + ww - 22
                            && mouse.y >= wy + 120 && mouse.y < wy + 120 + files_rows(wh) * 34
                        {
                            let row = (mouse.y - (wy + 120)) / 34;
                            let scroll = files_first(file_selection, files_rows(wh));
                            let count = disk.map_or(0, |root| directory_count(root, current_directory));
                            let clicked = scroll + row;
                            if clicked < count {
                                let open_now = clicked == file_selection || mouse.x >= wx + ww - 96;
                                file_selection = clicked;
                                if open_now {
                                    if let Some(file) = disk.and_then(|root|
                                        file_at_directory(root, current_directory, file_selection)) {
                                        if file.attributes & 0x10 != 0 && file.first_cluster >= 2
                                            && directory_depth < directory_stack.len() {
                                            directory_stack[directory_depth] = current_directory;
                                            directory_depth += 1;
                                            files_enter(&file.name);
                                            current_directory = file.first_cluster;
                                            file_selection = 0;
                                            render_file_listing(info, disk, file_selection, current_directory);
                                            serial_write(b"AOS folder opened\r\n");
                                        } else if &file.name[8..11] == b"TXT" {
                                            let file_length = read_file(disk.unwrap(), file, &mut file_buffer);
                                            opened_file = Some(file);
                                            render_file_view(info, file, &file_buffer[..file_length]);
                                            serial_write(b"AOS text file opened: ");
                                            serial_write(&file.name);
                                            serial_write(b"\r\n");
                                        } else {
                                            render_file_listing(info, disk, file_selection, current_directory);
                                        }
                                    }
                                } else {
                                    render_file_listing(info, disk, file_selection, current_directory);
                                }
                            }
                        }
                    }
                }
                continue;
            }
            if scan == 0x1d { ctrl = true; }
            else if scan == 0x9d { ctrl = false; }
            else if scan == 0x2a || scan == 0x36 { shift = true; }
            else if scan == 0xaa || scan == 0xb6 { shift = false; }
            else if scan & 0x80 == 0 && signin_open {
                mouse.erase(info);
                let action = aos_signin.key(scan);
                signin_action!(action);
                mouse.draw(info);
            }
            else if scan & 0x80 == 0 && oobe_open {
                mouse.erase(info);
                let action = aos_oobe.key(scan, shift);
                oobe_action!(action);
                mouse.draw(info);
            }
            else if scan & 0x80 == 0 && setup_open {
                mouse.erase(info);
                let action = aos_setup.key(info, scan);
                setup_action!(action);
                mouse.draw(info);
            }
            else if scan & 0x80 == 0 {
                if scan == 0x5b || scan == 0x5c || (ctrl && scan == 0x01) {
                    let open = !START_OPEN.load(Ordering::Relaxed);
                    START_OPEN.store(open, Ordering::Relaxed);
                    START_CARET.store(true, Ordering::Relaxed);
                    caret_tick = TICKS.load(Ordering::Relaxed);
                    start_query_length = 0;
                    start_selection = 0;
                    mouse.erase(info);
                    redraw_shell!();
                    if open { render_start_menu(info, &[], 0); }
                    mouse.draw(info);
                    serial_write(if open { b"AOS Start menu opened\r\n" }
                                 else { b"AOS Start menu closed\r\n" });
                    continue;
                }
                if START_OPEN.load(Ordering::Relaxed) {
                    mouse.erase(info);
                    match scan {
                        0x01 => {
                            if START_POWER_OPEN.swap(false, Ordering::Relaxed) {
                                render_start_menu(info, &start_query[..start_query_length], start_selection);
                            } else {
                                START_OPEN.store(false, Ordering::Relaxed);
                                redraw_shell!();
                            }
                        },
                        0x48 => start_selection = start_selection.saturating_sub(1),
                        0x50 => start_selection = (start_selection + 1).min(
                            start_app_count(&start_query[..start_query_length]).saturating_sub(1)),
                        0x0e => { start_query_length = start_query_length.saturating_sub(1); start_selection = 0; },
                        0x1c => {
                            if let Some(app) = start_app_at(&start_query[..start_query_length], start_selection) {
                                activate_application!(app);
                                serial_write(b"AOS Start launched: ");
                                serial_write(LABELS[app].as_bytes());
                                serial_write(b"\r\n");
                            }
                        }
                        _ => if let Some(byte) = scan_to_ascii(scan, shift) {
                            if start_query_length < start_query.len() {
                                start_query[start_query_length] = byte;
                                start_query_length += 1;
                                start_selection = 0;
                            }
                        }
                    }
                    START_CARET.store(true, Ordering::Relaxed);
                    caret_tick = TICKS.load(Ordering::Relaxed);
                    if START_OPEN.load(Ordering::Relaxed) {
                        render_start_menu(info, &start_query[..start_query_length], start_selection);
                    }
                    mouse.draw(info);
                    continue;
                }
                if !WINDOW_VISIBLE.load(Ordering::Relaxed) {
                    match scan {
                        0x4b => selected = taskbar_step(selected, -1),
                        0x4d => selected = taskbar_step(selected, 1),
                        0x1c => {
                            if selected != active { opened_file = None; }
                            active = selected;
                            mouse.erase(info);
                            redraw_current_window!();
                            mouse.draw(info);
                            serial_write(b"AOS window reopened\r\n");
                        }
                        _ => {}
                    }
                    continue;
                }
                if active == 7 && selected == 7 {
                    if ctrl && matches!(scan, 0x1f | 0x31 | 0x18) {
                        mouse.erase(info);
                        write_command!(match scan { 0x1f => write::SAVE, 0x31 => write::NEW, _ => write::OPEN });
                        mouse.draw(info);
                        continue;
                    }
                    if !ctrl {
                        match scan {
                            0x4b => write_cursor = write_cursor.saturating_sub(1),
                            0x4d => write_cursor = (write_cursor + 1).min(write_length),
                            0x47 => write_cursor = 0,
                            0x4f => write_cursor = write_length,
                            0x0e if write_cursor > 0 => {
                                write_buffer.copy_within(write_cursor..write_length,
                                                         write_cursor - 1);
                                write_cursor -= 1;
                                write_length -= 1;
                                write_modified = true;
                            }
                            0x53 if write_cursor < write_length => {
                                write_buffer.copy_within(write_cursor + 1..write_length,
                                                         write_cursor);
                                write_length -= 1;
                                write_modified = true;
                            }
                            _ => {
                                let letter = if scan == 0x1c { Some(b'\n') }
                                             else { scan_to_ascii(scan, shift) };
                                if let Some(letter) = letter {
                                    if write_length < write_buffer.len() {
                                        write_buffer.copy_within(write_cursor..write_length,
                                                                 write_cursor + 1);
                                        write_buffer[write_cursor] = letter;
                                        write_cursor += 1;
                                        write_length += 1;
                                        write_modified = true;
                                    }
                                } else if scan != 0x01 { continue; }
                            }
                        }
                        if scan != 0x01 {
                            write_dirty = true;
                            continue;
                        }
                    }
                }
                if active == 3 && selected == 3 {
                    if ctrl && scan == 0x26 {
                        // Ctrl+L clears terminal like bash
                        terminal_output_length = 0;
                        render_terminal(info, &terminal_output[..terminal_output_length],
                                        &terminal_line[..terminal_length]);
                        continue;
                    }
                    if scan == 0x48 {
                        // Up arrow recalls last command
                        terminal_line[..terminal_last_length]
                            .copy_from_slice(&terminal_last[..terminal_last_length]);
                        terminal_length = terminal_last_length;
                        render_terminal(info, &terminal_output[..terminal_output_length],
                                        &terminal_line[..terminal_length]);
                        continue;
                    }
                    if scan == 0x0e {
                        terminal_length = terminal_length.saturating_sub(1);
                    } else if scan == 0x1c {
                        let cmd = &terminal_line[..terminal_length];
                        serial_write(b"AOS terminal command: ");
                        serial_write(cmd);
                        serial_write(b"\r\n");
                        if terminal_length > 0 {
                            terminal_last[..terminal_length].copy_from_slice(cmd);
                            terminal_last_length = terminal_length;
                        }
                        if cmd == b"clear" {
                            terminal_output_length = 0;
                        } else if cmd == b"reboot" {
                            system_restart();
                        } else if cmd == b"poweroff" || cmd == b"shutdown" {
                            system_power_off(info);
                        } else {
                            let mut cmd_out = [0u8; 768];
                            let out_len = if terminal_length == 0 {
                                0
                            } else {
                                terminal_command(disk, info, cmd, &mut cmd_out)
                            };
                            // \x01 marks a prompt line; the prompt itself is drawn from the profile.
                            terminal_append(&mut terminal_output, &mut terminal_output_length, b"\x01");
                            terminal_append(&mut terminal_output, &mut terminal_output_length, cmd);
                            terminal_append(&mut terminal_output, &mut terminal_output_length, b"\n");
                            if out_len > 0 {
                                terminal_append(&mut terminal_output, &mut terminal_output_length, &cmd_out[..out_len]);
                                if cmd_out[out_len - 1] != b'\n' {
                                    terminal_append(&mut terminal_output, &mut terminal_output_length, b"\n");
                                }
                            }
                        }
                        terminal_length = 0;
                    } else if !ctrl {
                        if let Some(letter) = scan_to_ascii(scan, shift) {
                            if terminal_length < terminal_line.len() {
                                terminal_line[terminal_length] = letter;
                                terminal_length += 1;
                            }
                        }
                    }
                    if scan == 0x0e || scan == 0x1c || (!ctrl && scan_to_ascii(scan, shift).is_some()) {
                        render_terminal(info, &terminal_output[..terminal_output_length],
                                        &terminal_line[..terminal_length]);
                        continue;
                    }
                }
                if active == 8 && selected == 8 && scan == 0x14 {
                    mouse.erase(info);
                    update_test!();
                    mouse.draw(info);
                    continue;
                }
                match scan {
                    0x4b => selected = taskbar_step(selected, -1),
                    0x4d => selected = taskbar_step(selected, 1),
                    0x48 if active == 0 && opened_file.is_none() => {
                        file_selection = file_selection.saturating_sub(1);
                        render_file_listing(info, disk, file_selection, current_directory);
                    }
                    0x50 if active == 0 && opened_file.is_none() => {
                        let count = disk.map_or(0, |root| directory_count(root,
                            current_directory));
                        file_selection = (file_selection + 1).min(count.saturating_sub(1));
                        render_file_listing(info, disk, file_selection, current_directory);
                    }
                    0x31 if ctrl && active == 0 && opened_file.is_none() => {
                        // Ctrl+N: a new folder here.
                        if let Some(root) = disk {
                            match files_new_folder(root, current_directory) {
                                Some(index) => {
                                    file_selection = index;
                                    files_note_set(NOTE_CREATED, current_directory, file_selection);
                                    serial_write(b"AOS folder created\r\n");
                                }
                                None => files_note_set(NOTE_FAILED, current_directory, file_selection),
                            }
                            render_file_listing(info, disk, file_selection, current_directory);
                        }
                    }
                    0x53 if active == 0 && opened_file.is_none() => {
                        if let Some(root) = disk {
                            files_delete(root, current_directory, &mut file_selection);
                            render_file_listing(info, disk, file_selection, current_directory);
                        }
                    }
                    0x1c => {
                        if selected != active {
                            active = selected;
                            opened_file = None;
                            render_window(info, active, disk, file_selection, current_directory);
                            if active == 7 {
                                write::render(info, &write_buffer[..write_length], write_cursor, write_modified);
                            } else if active == 5 {
                                adisk::render(info);
                            } else if active == 3 {
                                render_terminal(info, &terminal_output[..terminal_output_length],
                                                &terminal_line[..terminal_length]);
                            } else if active == 8 {
                                update::render(info, &aos_update, info.kernel_source);
                            }
                            serial_write(b"Taskbar application selected: ");
                            serial_hex(active as u64);
                            serial_write(b"\r\n");
                        } else if active == 0 {
                            if let Some(file) = disk.and_then(|root|
                                file_at_directory(root, current_directory, file_selection)) {
                                if file.attributes & 0x10 != 0 && file.first_cluster >= 2
                                    && directory_depth < directory_stack.len() {
                                    directory_stack[directory_depth] = current_directory;
                                    directory_depth += 1;
                                    files_enter(&file.name);
                                    current_directory = file.first_cluster;
                                    file_selection = 0;
                                    render_window(info, 0, disk, file_selection,
                                                  current_directory);
                                    serial_write(b"AOS folder opened\r\n");
                                } else if &file.name[8..11] == b"TXT" {
                                    let file_length = read_file(disk.unwrap(), file, &mut file_buffer);
                                    opened_file = Some(file);
                                    render_file_view(info, file, &file_buffer[..file_length]);
                                    serial_write(b"AOS text file opened: ");
                                    serial_write(&file.name);
                                    serial_write(b"\r\n");
                                }
                            }
                        } else if active == 6 {
                            system_power_off(info);
                        } else if active == 8 {
                            mouse.erase(info);
                            update_action!();
                            mouse.draw(info);
                        }
                    }
                    0x01 => {
                        if opened_file.take().is_some() {
                            render_window(info, 0, disk, file_selection, current_directory);
                        } else if active == 0 && directory_depth > 0 {
                            directory_depth -= 1;
                            files_leave();
                            current_directory = directory_stack[directory_depth];
                            file_selection = 0;
                            render_window(info, 0, disk, file_selection, current_directory);
                        } else {
                            active = 0;
                            selected = 0;
                            render_window(info, active, disk, file_selection, current_directory);
                        }
                    }
                    _ => {}
                }
            }
        }
        let now = TICKS.load(Ordering::Relaxed);
        if signin_open && now.wrapping_sub(last_frame) >= 2 {
            last_frame = now;
            let action = aos_signin.tick(now);
            if action != signin::Action::None {
                mouse.erase(info);
                signin_action!(action);
                mouse.draw(info);
            }
            compositor_present(info, if mouse_ready { Some(&mouse) } else { None });
        } else if oobe_open && now.wrapping_sub(last_frame) >= 2 {
            last_frame = now;
            let action = aos_oobe.tick(now);
            if action != oobe::Action::None {
                mouse.erase(info);
                oobe_action!(action);
                mouse.draw(info);
            }
            compositor_present(info, if mouse_ready { Some(&mouse) } else { None });
        } else if setup_open && now.wrapping_sub(last_frame) >= 2 {
            last_frame = now;
            let action = aos_setup.tick(now);
            if action != setup::Action::None {
                mouse.erase(info);
                setup_action!(action);
                mouse.draw(info);
            }
            compositor_present(info, if mouse_ready { Some(&mouse) } else { None });
        } else if now.wrapping_sub(last_frame) >= 2 {
            last_frame = now;
            let shell_free = WINDOW_VISIBLE.load(Ordering::Relaxed)
                && !START_OPEN.load(Ordering::Relaxed);
            if drag_redraw && shell_free {
                drag_redraw = false;
                mouse.erase(info);
                redraw_current_window!();
                mouse.draw(info);
            }
            if active == 2 && shell_free && now.wrapping_sub(health_tick) >= 100 {
                health_tick = now;
                mouse.erase(info);
                render_system_health(info, disk);
                mouse.draw(info);
            }
            if START_OPEN.load(Ordering::Relaxed) && now.wrapping_sub(caret_tick) >= 53 {
                caret_tick = now;
                START_CARET.store(!START_CARET.load(Ordering::Relaxed), Ordering::Relaxed);
                mouse.erase(info);
                render_start_menu(info, &start_query[..start_query_length], start_selection);
                mouse.draw(info);
            }
            if write_dirty && active == 7 && WINDOW_VISIBLE.load(Ordering::Relaxed)
                && !START_OPEN.load(Ordering::Relaxed) {
                write::render(info, &write_buffer[..write_length], write_cursor, write_modified);
                write_dirty = false;
            }
            if TASKBAR_FOCUS.load(Ordering::Relaxed) != (selected * TASKBAR_TILE) as u64 {
                render_taskbar(info, selected);
            }
            if now.wrapping_sub(last_clock_check) >= 100 {
                last_clock_check = now;
                let minute = if drivers::installed(drivers::CLOCK) { read_clock().1 } else { 0 };
                if minute != clock_minute {
                    clock_minute = minute;
                    render_taskbar(info, selected);
                }
            }
            compositor_present(info, if mouse_ready { Some(&mouse) } else { None });
        }
        // Nothing to do: halt until the next timer interrupt (within 1 ms)
        // instead of spinning, so the CPU idles and stays cool.
        if inb(0x64) & 1 == 0 && !(absolute_mouse && absolute_pointer_pending()) {
            let before = rdtsc();
            unsafe { asm!("sti", "hlt", options(nomem, nostack)) };
            halted_cycles += rdtsc().wrapping_sub(before);
        }
        let tick = TICKS.load(Ordering::Relaxed);
        if tick.wrapping_sub(meter_tick) >= 100 {
            let stamp = rdtsc();
            let total = stamp.wrapping_sub(meter_start).max(1);
            let load = 100 - (halted_cycles.min(total) * 100 / total);
            CPU_LOAD.store(load, Ordering::Relaxed);
            power::follow_load(load);
            meter_tick = tick;
            meter_start = stamp;
            halted_cycles = 0;
        }
    }
}

struct FrameAllocator<'a> {
    info: &'a BootInfo,
    descriptor: usize,
    next: u64,
    remaining: u64,
}

impl<'a> FrameAllocator<'a> {
    fn new(info: &'a BootInfo) -> Self {
        Self { info, descriptor: 0, next: 0, remaining: 0 }
    }

    fn allocate(&mut self) -> Option<u64> {
        loop {
            if self.remaining != 0 {
                let page = self.next;
                self.next += 4096;
                self.remaining -= 1;
                FRAMES_USED.fetch_add(1, Ordering::Relaxed);
                unsafe { write_bytes(page as *mut u8, 0, 4096) };
                return Some(page);
            }
            let offset = self.descriptor.checked_mul(self.info.descriptor_size)?;
            if offset.checked_add(40)? > self.info.memory_map_size {
                return None;
            }
            self.descriptor += 1;
            let base = unsafe { self.info.memory_map.add(offset) };
            let kind = unsafe { read_unaligned(base as *const u32) };
            let address = unsafe { read_unaligned(base.add(8) as *const u64) };
            let pages = unsafe { read_unaligned(base.add(24) as *const u64) };
            if kind == 7 && address >= 0x100000 && address < 0x1_0000_0000 {
                self.next = address;
                self.remaining = pages.min((0x1_0000_0000 - address) / 4096);
            }
        }
    }

    fn allocate_contiguous(&mut self, count: usize) -> Option<u64> {
        if count == 0 {
            return None;
        }
        let needed = count as u64;
        loop {
            if self.remaining >= needed {
                let base = self.next;
                self.next += needed * 4096;
                self.remaining -= needed;
                FRAMES_USED.fetch_add(needed, Ordering::Relaxed);
                unsafe { write_bytes(base as *mut u8, 0, count * 4096) };
                return Some(base);
            }
            let offset = self.descriptor.checked_mul(self.info.descriptor_size)?;
            if offset.checked_add(40)? > self.info.memory_map_size {
                return None;
            }
            self.descriptor += 1;
            let base = unsafe { self.info.memory_map.add(offset) };
            let kind = unsafe { read_unaligned(base as *const u32) };
            let address = unsafe { read_unaligned(base.add(8) as *const u64) };
            let pages = unsafe { read_unaligned(base.add(24) as *const u64) };
            if kind == 7 && address >= 0x100000 && address < 0x1_0000_0000 {
                self.next = address;
                self.remaining = pages.min((0x1_0000_0000 - address) / 4096);
            }
        }
    }
}

fn install_identity_paging(frames: &mut FrameAllocator<'_>) -> Option<u64> {
    let pml4 = frames.allocate()?;
    let pdpt = frames.allocate()?;
    unsafe { ((pml4 as *mut u64).add(0)).write(pdpt | 0x3) };
    for gb in 0..4u64 {
        let directory = frames.allocate()?;
        unsafe { ((pdpt as *mut u64).add(gb as usize)).write(directory | 0x3) };
        for page in 0..512u64 {
            let physical = (gb * 512 + page) * 0x200000;
            let cache_disable = if physical >= 0xe0000000 { 0x10 } else { 0 };
            unsafe {
                ((directory as *mut u64).add(page as usize))
                    .write(physical | 0x83 | cache_disable);
            }
        }
    }
    unsafe { asm!("mov cr3, {}", in(reg) pml4, options(nostack, preserves_flags)) };
    Some(pml4)
}

fn install_timer(frames: &mut FrameAllocator<'_>) -> Option<u64> {
    let table = frames.allocate()?;
    let handler = aos_timer_isr as *const () as usize as u64;
    let selector: u16;
    unsafe { asm!("mov {0:x}, cs", out(reg) selector, options(nomem, nostack)) };
    let gate = IdtEntry {
        offset_low: handler as u16,
        selector,
        ist: 0,
        flags: 0x8e,
        offset_mid: (handler >> 16) as u16,
        offset_high: (handler >> 32) as u32,
        reserved: 0,
    };
    unsafe { ((table as *mut IdtEntry).add(0x20)).write(gate) };
    let wake = aos_wake_isr as *const () as usize as u64;
    let wake_gate = IdtEntry {
        offset_low: wake as u16,
        offset_mid: (wake >> 16) as u16,
        offset_high: (wake >> 32) as u32,
        ..gate
    };
    for vector in 0x21..0x30 {
        unsafe { ((table as *mut IdtEntry).add(vector)).write(wake_gate) };
    }
    let pointer = IdtPointer { limit: 4095, base: table };
    unsafe { asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack)) };

    // Remap the legacy PIC to vectors 0x20..0x2f and unmask IRQ0 only.
    outb(0x20, 0x11);
    outb(0xa0, 0x11);
    outb(0x21, 0x20);
    outb(0xa1, 0x28);
    outb(0x21, 0x04);
    outb(0xa1, 0x02);
    outb(0x21, 0x01);
    outb(0xa1, 0x01);
    outb(0x21, 0xfe);
    outb(0xa1, 0xff);
    outb(0x43, 0x36);
    let divisor = 1193u16;              // about 1000 PIT interrupts per second
    outb(0x40, divisor as u8);
    outb(0x40, (divisor >> 8) as u8);
    unsafe { asm!("sti", options(nomem, nostack)) };
    Some(table)
}

/// Apps 1 (Notes, replaced by Write) and 4 (the Store) have been removed;
/// their slots stay empty so the other app ids keep their numbers.
const LABELS: [&str; 10] = ["Files", "", "System Health", "Terminal", "", "ADisk", "Power",
                            "Write", "Update", "Install AOS"];
const APP_COLOURS: [[u8; 3]; 10] = [
    [71, 148, 244], [245, 178, 75], [105, 145, 218], [38, 53, 86],
    [74, 185, 207], [132, 115, 226], [224, 99, 118], [78, 122, 230],
    [46, 164, 120], [92, 98, 218],
];

fn system_power_off(info: &BootInfo) -> ! {
    serial_write(b"AOS power off requested\r\n");
    // A Shutting down screen (the emblem and spinner) for about a second and
    // a half while the timer still runs, then the machine really powers off.
    CURSOR_HIDDEN.store(true, Ordering::Relaxed);
    let began = TICKS.load(Ordering::Relaxed);
    loop {
        let now = TICKS.load(Ordering::Relaxed).wrapping_sub(began);
        if now >= 150 { break; }
        oobe::shutting_down(info, now);
        compositor_present(info, None);
        unsafe { asm!("hlt") };
    }
    unsafe { asm!("cli") };
    if info.version >= 5 { power::acpi_power_off(info.rsdp); }
    outw(0x604, 0x2000);  // QEMU ACPI shutdown
    outw(0xb004, 0x2000); // Bochs/older QEMU shutdown
    serial_write(b"AOS power off did not take effect\r\n");
    loop { unsafe { asm!("hlt") }; }
}

fn system_restart() -> ! {
    serial_write(b"AOS restart requested\r\n");
    unsafe { asm!("cli") };
    // Full PCI/PIIX hard platform reset: resets CPU, PIC, PIT, VGA, ATA, and UEFI cleanly.
    outb(0xcf9, 0x02);
    outb(0xcf9, 0x06);
    // Fallback 1: 8042 keyboard controller reset pulse.
    let _ = ps2_write(0x64, 0xfe);
    // Fallback 2: intentional triple fault with zero-length IDT.
    let null_idt = IdtPointer { limit: 0, base: 0 };
    unsafe {
        asm!("lidt [{}]", in(reg) &null_idt, options(readonly, nostack));
        asm!("int3");
    }
    loop { unsafe { asm!("hlt") }; }
}

fn render_desktop(info: &BootInfo, disk: Option<RootInfo>) {
    // The desktop starts empty: no window opens until the user opens an app.
    let _ = disk;
    paint_wallpaper(info);
    render_taskbar(info, 0);
}

fn paint_wallpaper(info: &BootInfo) {
    paint_wallpaper_region(info, 0, 0, info.width, info.height);
    render_top_bar(info);
}

fn render_top_bar(info: &BootInfo) {
    paint_wallpaper_region(info, 0, 0, info.width, 44);
    frosted_glass_rounded_rect(info, 0, 0, info.width, 44, 0, [242, 247, 255], 195, 8);
    blend_hline(info, 0, 43, info.width, [255, 255, 255], 150);
    draw_text(info, 20, 4, "AOS", 2, [52, 70, 168]);
    fill_rect(info, 80, 12, 1, 20, [194, 208, 232]);
    let label = if WINDOW_VISIBLE.load(Ordering::Relaxed) {
        LABELS[SHELL_ACTIVE.load(Ordering::Relaxed)]
    } else { "Desktop" };
    draw_text(info, 101, 4, label, 2, [46, 64, 100]);
    const HINTS: &str = "Win: Start   Left/Right: apps   Enter: open";
    let hints_x = info.width.saturating_sub(text_width(HINTS, 1) + 24);
    if hints_x > 101 + text_width(label, 2) + 24 {
        draw_text(info, hints_x, 14, HINTS, 1, [89, 111, 152]);
    }
}

/// Sine of a turn fraction: `turn` in 1/4096ths of a turn, result -2048..=2048.
fn wave_sin(turn: i64) -> i64 {
    let a = turn.rem_euclid(4096);
    let x = if a < 2048 { a } else { a - 4096 };
    let y = 4 * x * (2048 - x.abs()) / 2048;
    y + 225 * (y * y.abs() / 2048 - y) / 1000
}

/// The wallpaper: a deep indigo-to-blue gradient with soft colour blooms and
/// three glowing silk ribbons that weave across the screen. It is painted once
/// into the cached wallpaper buffer.
fn wallpaper_colour(w: i64, h: i64, x: i64, y: i64) -> [u8; 3] {
    // Base gradient along the diagonal.
    let u = (x * 1024 / w + y * 1024 / h) / 2;
    let stops: [(i64, [i64; 3]); 3] = [(0, [16, 14, 70]), (512, [62, 40, 172]), (1024, [30, 122, 228])];
    let (lo, hi) = if u < 512 { (stops[0], stops[1]) } else { (stops[1], stops[2]) };
    let t = (u - lo.0) * 1024 / (hi.0 - lo.0);
    let mut rgb = [0i64; 3];
    for c in 0..3 { rgb[c] = lo.1[c] + (hi.1[c] - lo.1[c]) * t.clamp(0, 1024) / 1024; }
    let blend = |rgb: &mut [i64; 3], colour: [i64; 3], alpha: i64| {
        let alpha = alpha.clamp(0, 255);
        for c in 0..3 { rgb[c] = (rgb[c] * (255 - alpha) + colour[c] * alpha) / 255; }
    };
    // Soft colour blooms.
    for (cx, cy, radius, colour, strength) in [
        (w * 4 / 5, h / 4, w * 3 / 5, [196, 92, 236], 120i64),
        (w / 6, h * 9 / 10, w * 2 / 3, [60, 200, 250], 140i64),
    ] {
        let (dx, dy) = (x - cx, y - cy);
        let distance = dx * dx + dy * dy;
        let radius2 = radius * radius;
        if distance < radius2 { blend(&mut rgb, colour, (radius2 - distance) * strength / radius2); }
    }
    // Silk: bundles of thin glowing strands that sweep across and cross each other.
    // Each bundle: centre height, swing, waves across the screen (in 1/4096 turns),
    // phase, colour, strength.
    let bundles: [(i64, i64, i64, i64, [i64; 3], i64); 3] = [
        (h * 50 / 100, h * 17 / 100, 4096, 300, [88, 210, 255], 200),
        (h * 62 / 100, h * 14 / 100, 5300, 2100, [186, 110, 255], 210),
        (h * 40 / 100, h * 12 / 100, 3400, 3300, [255, 120, 206], 150),
    ];
    for (base, swing, waves, phase, colour, strength) in bundles {
        for strand in 0..5i64 {
            let turn = x * waves / w + phase + strand * 55;
            let wobble = wave_sin(turn) + wave_sin(turn * 23 / 10 + phase) * 30 / 100;
            let centre = base + strand * h * 13 / 1000 + swing * wobble / 2660;
            let d = (y - centre).abs();
            let thick = h * 4 / 1000 + 1;
            let fade = 255 - strand * 38;
            // Wide soft glow, then the thin bright strand with a white core.
            let glow = thick * 9;
            if d < glow {
                blend(&mut rgb, colour, (glow - d) * (glow - d) * strength / (glow * glow) / 5 * fade / 255);
                if d < thick {
                    let k = (thick - d) * 1024 / thick;
                    blend(&mut rgb, colour, k * strength / 1024 * fade / 255);
                    if d * 3 < thick { blend(&mut rgb, [255, 255, 255], 90 * fade / 255); }
                }
            }
        }
    }
    // The giant glass A: the AOS emblem, huge and faint, with a bright rim.
    glass_emblem(&mut rgb, w, h, x, y);
    // Gentle vignette keeps the corners deep.
    let (nx, ny) = ((x - w / 2) * 1024 / w, (y - h / 2) * 1024 / h);
    let edge = ((nx * nx + ny * ny) / 1024).min(1024);
    blend(&mut rgb, [8, 8, 40], edge * 60 / 1024);
    [rgb[0] as u8, rgb[1] as u8, rgb[2] as u8]
}

/// Squared distance from a point to a line segment (all in 1/16 units).
fn segment_distance2(px: i64, py: i64, a: (i32, i32), b: (i32, i32)) -> i64 {
    let (ax, ay, bx, by) = (a.0 as i64 * 16, a.1 as i64 * 16, b.0 as i64 * 16, b.1 as i64 * 16);
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0 { 0 } else { ((px - ax) * dx + (py - ay) * dy).clamp(0, len2) };
    let (qx, qy) = if len2 == 0 { (ax, ay) } else { (ax + dx * t / len2, ay + dy * t / len2) };
    (px - qx) * (px - qx) + (py - qy) * (py - qy)
}

fn polygon_contains(px: i64, py: i64, shape: &[(i32, i32)]) -> bool {
    let mut odd = false;
    for edge in 0..shape.len() {
        let (a, b) = (shape[edge], shape[(edge + 1) % shape.len()]);
        let (ax, ay, bx, by) = (a.0 as i64 * 16, a.1 as i64 * 16, b.0 as i64 * 16, b.1 as i64 * 16);
        if (ay > py) != (by > py) {
            let (left, right) = ((px - ax) * (by - ay), (bx - ax) * (py - ay));
            if (by > ay && left < right) || (by < ay && left > right) { odd = !odd; }
        }
    }
    odd
}

fn polygon_distance2(px: i64, py: i64, shape: &[(i32, i32)]) -> i64 {
    (0..shape.len()).map(|edge| segment_distance2(px, py, shape[edge], shape[(edge + 1) % shape.len()]))
        .min().unwrap_or(i64::MAX)
}

/// Blends a large, translucent, glossy AOS emblem into the wallpaper pixel.
fn glass_emblem(rgb: &mut [i64; 3], w: i64, h: i64, x: i64, y: i64) {
    use boot_protocol::emblem::{A, BOLT, COUNTER, UNITS};
    let size = h * 92 / 100;                       // pixels for the 40-unit artwork
    let (left, top) = (w / 2 - size / 2, h * 46 / 100 - size / 2);
    let scale = UNITS as i64 * 16;                 // 1/16 units across `size`
    let (px, py) = ((x - left) * scale / size, (y - top) * scale / size);
    let blend = |rgb: &mut [i64; 3], colour: [i64; 3], alpha: i64| {
        let alpha = alpha.clamp(0, 255);
        for c in 0..3 { rgb[c] = (rgb[c] * (255 - alpha) + colour[c] * alpha) / 255; }
    };
    // Roughly the artwork's box plus the glow margin.
    let margin = 14 * scale / size.max(1);
    if px < -margin || py < -margin || px > scale + margin || py > scale + margin { return; }
    let pixel = scale / size.max(1);               // one screen pixel in 1/16 units
    let body = polygon_contains(px, py, A) && !polygon_contains(px, py, COUNTER);
    let d2 = polygon_distance2(px, py, A).min(polygon_distance2(px, py, COUNTER));
    let rim = (pixel * 2).max(1);
    if body {
        // Glass: lighter at the top, a diagonal sheen, a bright rim.
        let down = (py * 100 / scale).clamp(0, 100);
        let mut alpha = 46 - down * 28 / 100;
        let band = (px + py * 2 - scale / 2).rem_euclid(scale / 3);
        if band < scale / 24 { alpha += 14; }
        blend(rgb, [236, 242, 255], alpha);
        if d2 < rim * rim { blend(rgb, [255, 255, 255], 120); }
        else if d2 < rim * rim * 4 { blend(rgb, [255, 255, 255], 42); }
    } else if d2 < margin * margin {
        // Soft halo outside the glass.
        let falloff = 255 - (d2 * 255 / (margin * margin));
        blend(rgb, [150, 170, 255], falloff * falloff / 255 * 30 / 255);
    }
    if polygon_contains(px, py, BOLT) {
        blend(rgb, [70, 190, 255], 90);
        if polygon_distance2(px, py, BOLT) < rim * rim { blend(rgb, [190, 235, 255], 130); }
    }
}

fn paint_wallpaper_region(info: &BootInfo, x: usize, y: usize,
                          width: usize, height: usize) {
    let x1 = x.saturating_add(width).min(info.width);
    let y1 = y.saturating_add(height).min(info.height);
    if x >= x1 || y >= y1 { return; }
    let copy_w = x1 - x;
    let wp = WALLPAPER_PTR.load(Ordering::Relaxed) as *const u32;
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    if !wp.is_null() && !bb.is_null() {
        for py in y..y1 {
            let off = py * info.width + x;
            unsafe {
                copy_nonoverlapping(wp.add(off), bb.add(off), copy_w);
            }
        }
        mark_dirty(x, y, copy_w, y1 - y);
        return;
    }
    let w = info.width as i64;
    let h = info.height as i64;
    if w == 0 || h == 0 { return; }
    for py in y..y1 {
        for px in x..x1 {
            put_pixel(info, px, py, wallpaper_colour(w, h, px as i64, py as i64));
        }
    }
}

/// The window's size and its centred home position.
fn window_home(info: &BootInfo) -> (usize, usize, usize, usize) {
    let width = (info.width * 3 / 5).min(780);
    let height = (info.height * 3 / 5).min(480);
    ((info.width - width) / 2, (info.height - height) / 2 - 12, width, height)
}

/// Keeps a window at (x, y) entirely on screen, between the top bar and the
/// taskbar.
fn clamp_window(info: &BootInfo, x: isize, y: isize) -> (usize, usize) {
    let (_, home_y, width, height) = window_home(info);
    let max_x = info.width.saturating_sub(width) as isize;
    let low_y = 44.min(home_y) as isize;
    let max_y = info.height.saturating_sub(TASKBAR_BUFFER_HEIGHT + height).max(home_y) as isize;
    (x.clamp(0, max_x) as usize, y.clamp(low_y, max_y) as usize)
}

fn window_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    if WINDOW_MAXIMIZED.load(Ordering::Relaxed) {
        return (0, 44, info.width, info.height - TASKBAR_BUFFER_HEIGHT - 44);
    }
    let (home_x, home_y, width, height) = window_home(info);
    let (x, y) = clamp_window(info,
        home_x as isize + WINDOW_OFFSET_X.load(Ordering::Relaxed),
        home_y as isize + WINDOW_OFFSET_Y.load(Ordering::Relaxed));
    (x, y, width, height)
}

/// Moves the (restored) window so its top-left corner is at (x, y).
fn move_window_to(info: &BootInfo, x: isize, y: isize) {
    let (home_x, home_y, _, _) = window_home(info);
    let (x, y) = clamp_window(info, x, y);
    WINDOW_OFFSET_X.store(x as isize - home_x as isize, Ordering::Relaxed);
    WINDOW_OFFSET_Y.store(y as isize - home_y as isize, Ordering::Relaxed);
}

fn render_window(info: &BootInfo, active: usize, disk: Option<RootInfo>,
                 selection: usize, directory: u32) {
    WINDOW_VISIBLE.store(true, Ordering::Relaxed);
    SHELL_ACTIVE.store(active, Ordering::Relaxed);
    let (x, y, width, height) = window_rect(info);
    let maximized = WINDOW_MAXIMIZED.load(Ordering::Relaxed);
    if !maximized {
        paint_wallpaper_region(info, x.saturating_sub(24), y.saturating_sub(20),
                               width + 48, height + 50);
        // Smooth 4-layer feathered drop shadow.
        rounded_rect(info, x.saturating_sub(20), y.saturating_sub(6), width + 40, height + 36,
                     32, [12, 22, 58], 14);
        rounded_rect(info, x.saturating_sub(14), y.saturating_sub(3), width + 28, height + 26,
                     27, [14, 26, 66], 18);
        rounded_rect(info, x.saturating_sub(8), y, width + 16, height + 16,
                     23, [15, 30, 72], 22);
        rounded_rect(info, x.saturating_sub(3), y + 2, width + 6, height + 8,
                     20, [16, 33, 75], 24);
    }
    let radius = if maximized { 0 } else { 18 };
    rounded_rect(info, x, y, width, height, radius, [248, 250, 255], 255);
    rounded_rect(info, x + 1, y + 1, width - 2, 48,
                 radius, [235, 242, 252], 255);
    fill_rect(info, x + 1, y + 19, width - 2, 30, [235, 242, 252]);
    fill_rect(info, x + 1, y + 49, width - 2, 1, [221, 229, 241]);
    draw_text(info, x + 24, y + 9, LABELS[active], 2, [31, 48, 83]);
    render_window_controls(info, x + width - 8 - 3 * WINDOW_BUTTON_WIDTH, y);
    if active == 0 {
        render_file_listing(info, disk, selection, directory);
    } else if active == 2 {
        render_system_health(info, disk);
    } else if active == 6 {
        draw_text(info, x + 32, y + 84, "POWER OPTIONS", 2, [28, 52, 105]);
        draw_text(info, x + 32, y + 114, "Choose an action below, or press Enter (Power Off), R (Restart), Esc (Cancel).", 1, [76, 96, 132]);
        let cards_w = 3 * 164 + 2 * 24;
        let sx = x + (width.saturating_sub(cards_w)) / 2;
        let cy = y + 152;
        // Card 1: Shut Down
        rounded_rect(info, sx, cy, 164, 148, 16, [252, 236, 239], 255);
        rounded_rect(info, sx + 56, cy + 26, 52, 52, 16, [224, 72, 92], 255);
        draw_app_symbol(info, 6, sx + 58, cy + 28, [224, 72, 92]);
        draw_text(info, sx + 34, cy + 92, "Shut Down", 2, [152, 34, 52]);
        draw_text(info, sx + 48, cy + 122, "Enter key", 1, [145, 86, 98]);
        // Card 2: Restart
        let rx = sx + 188;
        rounded_rect(info, rx, cy, 164, 148, 16, [232, 243, 255], 255);
        rounded_rect(info, rx + 56, cy + 26, 52, 52, 16, [44, 136, 238], 255);
        circle(info, rx + 82, cy + 52, 13, [255, 255, 255], 255);
        circle(info, rx + 82, cy + 52, 9, [44, 136, 238], 255);
        fill_rect(info, rx + 82, cy + 38, 14, 12, [44, 136, 238]);
        fill_rect(info, rx + 82, cy + 37, 10, 4, [255, 255, 255]);
        fill_rect(info, rx + 88, cy + 37, 4, 10, [255, 255, 255]);
        draw_text(info, rx + 46, cy + 92, "Restart", 2, [28, 76, 152]);
        draw_text(info, rx + 62, cy + 122, "R key", 1, [82, 112, 156]);
        // Card 3: Cancel
        let cx = sx + 376;
        rounded_rect(info, cx, cy, 164, 148, 16, [238, 242, 250], 255);
        rounded_rect(info, cx + 56, cy + 26, 52, 52, 16, [118, 136, 168], 255);
        for step in 0..16 {
            fill_rect(info, cx + 74 + step, cy + 44 + step, 2, 2, [255, 255, 255]);
            fill_rect(info, cx + 90 - step, cy + 44 + step, 2, 2, [255, 255, 255]);
        }
        draw_text(info, cx + 48, cy + 92, "Cancel", 2, [49, 66, 98]);
        draw_text(info, cx + 56, cy + 122, "Esc key", 1, [96, 112, 142]);
    } else if active == 5 {
        adisk::render(info);
    } else if active == 7 {
        draw_text(info, x + 32, y + 88, "DOCUMENT.TXT", 2, [28, 52, 105]);
    } else {
        draw_text(info, x + 32, y + 88, "AOS - 64-bit kernel preview", 2, [28, 52, 105]);
        draw_text(info, x + 32, y + 130, "UEFI boot services have exited.", 2, [49, 68, 105]);
        draw_text(info, x + 32, y + 158, "Framebuffer and input run in the kernel.", 2, [49, 68, 105]);
    }
    render_taskbar(info, active);
    render_top_bar(info);
}

// ----- Files: the path being browsed, and the note shown in its status bar.

static mut FILES_PATH: [[u8; 11]; 8] = [[b' '; 11]; 8];
static FILES_DEPTH: AtomicUsize = AtomicUsize::new(0);
/// A status note (code in the top byte) and where it applies: it is shown
/// only while the same folder and item are still selected.
static FILES_NOTE: AtomicU64 = AtomicU64::new(0);
const NOTE_CONFIRM: u8 = 1;
const NOTE_CREATED: u8 = 2;
const NOTE_DELETED: u8 = 3;
const NOTE_NOT_EMPTY: u8 = 4;
const NOTE_FAILED: u8 = 5;

fn files_enter(name: &[u8; 11]) {
    let depth = FILES_DEPTH.load(Ordering::Relaxed);
    if depth < 8 {
        unsafe { (*core::ptr::addr_of_mut!(FILES_PATH))[depth] = *name; }
        FILES_DEPTH.store(depth + 1, Ordering::Relaxed);
    }
}

fn files_leave() {
    let depth = FILES_DEPTH.load(Ordering::Relaxed);
    FILES_DEPTH.store(depth.saturating_sub(1), Ordering::Relaxed);
}

fn files_home() { FILES_DEPTH.store(0, Ordering::Relaxed); }

fn files_note_key(directory: u32, selection: usize) -> u64 {
    (directory as u64) << 24 | (selection as u64 & 0xff_ffff)
}

fn files_note_set(code: u8, directory: u32, selection: usize) {
    FILES_NOTE.store((code as u64) << 56 | files_note_key(directory, selection), Ordering::Relaxed);
}

fn files_note(directory: u32, selection: usize) -> u8 {
    let note = FILES_NOTE.load(Ordering::Relaxed);
    if note & 0x00ff_ffff_ffff_ffff == files_note_key(directory, selection) { (note >> 56) as u8 } else { 0 }
}

/// "NAME.EXT" for an 8.3 directory name.
fn short_name(name: &[u8; 11], text: &mut TextBuf) {
    for &letter in &name[..8] { if letter != b' ' { text.push(&[letter]); } }
    if name[8] != b' ' {
        text.push(b".");
        for &letter in &name[8..11] { if letter != b' ' { text.push(&[letter]); } }
    }
}

/// Rows the Files list shows, and the first one shown for a selection.
fn files_rows(height: usize) -> usize { (height.saturating_sub(170) / 34).clamp(1, 10) }
fn files_first(selection: usize, rows: usize) -> usize { selection.saturating_sub(rows - 1) }

/// The toolbar's New folder and Delete buttons: (x, width) each, for a list
/// pane that starts at `x` and is `width` wide.
fn files_buttons(x: usize, width: usize) -> ((usize, usize), (usize, usize)) {
    let delete = (x + width.saturating_sub(22 + 76), 76);
    let new = (delete.0.saturating_sub(8 + 108), 108);
    (new, delete)
}

/// Creates a folder with a free name in `directory`, returning its index.
fn files_new_folder(root: RootInfo, directory: u32) -> Option<usize> {
    let mut name = *b"NEWFOLDR   ";
    for attempt in 2..100u8 {
        if find_in(root, directory, &name).is_none() { break; }
        name = *b"NEWFOL00   ";
        name[6] = b'0' + attempt / 10;
        name[7] = b'0' + attempt % 10;
    }
    if find_in(root, directory, &name).is_some() { return None; }
    make_directory(root, directory, &name)?;
    let mut index = 0usize;
    while let Some(file) = file_at_directory(root, directory, index) {
        if file.name == name { return Some(index); }
        index += 1;
    }
    None
}

/// Delete on the selected item: the first press asks, the second removes it.
fn files_delete(root: RootInfo, directory: u32, selection: &mut usize) {
    let Some(file) = file_at_directory(root, directory, *selection) else { return };
    if files_note(directory, *selection) != NOTE_CONFIRM {
        files_note_set(NOTE_CONFIRM, directory, *selection);
        return;
    }
    if delete_entry(root, directory, &file.name) {
        let count = directory_count(root, directory);
        *selection = (*selection).min(count.saturating_sub(1));
        files_note_set(NOTE_DELETED, directory, *selection);
        serial_write(b"AOS Files item deleted\r\n");
    } else {
        files_note_set(if file.attributes & 0x10 != 0 { NOTE_NOT_EMPTY } else { NOTE_FAILED },
                       directory, *selection);
    }
}

fn draw_file_list(info: &BootInfo, x: usize, y: usize, width: usize, height: usize,
                  disk: Option<RootInfo>, selection: usize, directory: u32) {
    // Toolbar: [< Back] [Home / folder / folder] [New folder] [Delete]
    let can_back = directory != 0;
    rounded_rect(info, x + 22, y + 60, 72, 28, 12,
                 if can_back { [224, 236, 255] } else { [237, 241, 249] }, 255);
    draw_text(info, x + 32, y + 64, "< Back", 1,
              if can_back { [36, 86, 178] } else { [152, 166, 190] });
    let ((new_x, new_w), (del_x, del_w)) = files_buttons(x, width);
    let count = disk.map_or(0, |root| directory_count(root, directory));
    let picked = disk.and_then(|root| file_at_directory(root, directory, selection));
    let note = files_note(directory, selection);

    let crumb_x = x + 104;
    let crumb_w = new_x.saturating_sub(crumb_x + 8);
    rounded_rect(info, crumb_x, y + 60, crumb_w, 28, 12, [238, 243, 252], 255);
    let mut path = TextBuf::new();
    path.push(b"Home");
    let depth = FILES_DEPTH.load(Ordering::Relaxed).min(8);
    for level in 0..depth {
        path.push(b"  /  ");
        short_name(unsafe { &(*core::ptr::addr_of!(FILES_PATH))[level] }, &mut path);
    }
    draw_text_fit(info, crumb_x + 14, y + 64, path.as_str(), 1, [48, 68, 106], crumb_w.saturating_sub(28));
    rounded_rect(info, new_x, y + 60, new_w, 28, 12, [224, 236, 255], 255);
    draw_text(info, new_x + 14, y + 64, "+ New folder", 1, [36, 86, 178]);
    let armed = note == NOTE_CONFIRM;
    rounded_rect(info, del_x, y + 60, del_w, 28, 12,
                 if armed { [224, 72, 92] } else if picked.is_some() { [252, 232, 236] } else { [237, 241, 249] }, 255);
    draw_text(info, del_x + if armed { 14 } else { 16 }, y + 64, if armed { "Sure?" } else { "Delete" }, 1,
              if armed { [255, 255, 255] } else if picked.is_some() { [168, 40, 62] } else { [152, 166, 190] });

    // Column headers.
    draw_text(info, x + 58, y + 98, "Name", 1, [118, 134, 162]);
    draw_text(info, x + width.saturating_sub(300), y + 98, "Type", 1, [118, 134, 162]);
    draw_text(info, x + width.saturating_sub(196), y + 98, "Size", 1, [118, 134, 162]);
    fill_rect(info, x + 22, y + 116, width.saturating_sub(44), 1, [224, 232, 245]);

    let Some(root) = disk else {
        draw_text(info, x + 32, y + 132, "No storage volume found", 2, [145, 52, 70]);
        return;
    };

    let max_rows = files_rows(height);
    let first = files_first(selection, max_rows);
    let row_w = width.saturating_sub(44);
    for row in 0..max_rows {
        let index = first + row;
        let Some(file) = file_at_directory(root, directory, index) else { break };
        let ry = y + 120 + row * 34;
        let is_dir = file.attributes & 0x10 != 0;
        let is_text = &file.name[8..11] == b"TXT";

        if index == selection {
            rounded_rect(info, x + 22, ry, row_w, 30, 10, [219, 234, 254], 255);
        }

        // Crisp mini icon per item type
        let ix = x + 32;
        let iy = ry + 6;
        if is_dir {
            rounded_rect(info, ix, iy + 2, 9, 5, 2, [78, 152, 245], 255);
            rounded_rect(info, ix, iy + 5, 18, 12, 3, [64, 140, 240], 255);
        } else {
            rounded_rect(info, ix + 2, iy, 14, 18, 3, [255, 255, 255], 255);
            stroke_rect(info, ix + 2, iy, 14, 18, [160, 178, 210]);
            if is_text {
                fill_rect(info, ix + 5, iy + 5, 8, 2, [140, 162, 200]);
                fill_rect(info, ix + 5, iy + 9, 8, 2, [140, 162, 200]);
                fill_rect(info, ix + 5, iy + 13, 5, 2, [140, 162, 200]);
            } else {
                fill_rect(info, ix + 5, iy + 8, 8, 5, [180, 192, 218]);
            }
        }

        let mut name = TextBuf::new();
        short_name(&file.name, &mut name);
        draw_text_fit(info, x + 58, ry + 6, name.as_str(), 1, [33, 50, 86],
                      width.saturating_sub(58 + 300 + 12));

        draw_text(info, x + width.saturating_sub(300), ry + 6,
                  if is_dir { "Folder" } else if is_text { "Text file" } else { "File" }, 1, [96, 116, 152]);
        if !is_dir { draw_size_bytes(info, x + width.saturating_sub(196), ry + 6, file.size); }

        if index == selection && (is_dir || is_text) {
            let ox = x + width.saturating_sub(88);
            rounded_rect(info, ox, ry + 4, 56, 22, 8, [64, 138, 240], 255);
            draw_text(info, ox + 11, ry + 5, "Open", 1, [255, 255, 255]);
        }
    }

    // Status bar: item count and the selected item, or what just happened.
    let sy = y + height.saturating_sub(34);
    fill_rect(info, x + 22, sy - 6, width.saturating_sub(44), 1, [224, 232, 245]);
    let mut status = TextBuf::new();
    let mut colour = [96, 116, 152];
    match note {
        NOTE_CONFIRM => {
            status.push(b"Press Delete again to remove ");
            if let Some(file) = picked { short_name(&file.name, &mut status); }
            colour = [168, 40, 62];
        }
        NOTE_CREATED => { status.push(b"Folder created"); }
        NOTE_DELETED => { status.push(b"Deleted"); }
        NOTE_NOT_EMPTY => { status.push(b"That folder is not empty, so it was kept"); colour = [168, 40, 62]; }
        NOTE_FAILED => { status.push(b"Could not complete that"); colour = [168, 40, 62]; }
        _ => {
            status.num(count as u64).push(if count == 1 { b" item" } else { b" items" });
            if let Some(file) = picked {
                status.push(b"   |   ");
                short_name(&file.name, &mut status);
                if file.attributes & 0x10 == 0 { status.push(b"   ").size(file.size as u64); }
            }
        }
    }
    draw_text_fit(info, x + 24, sy, status.as_str(), 1, colour, width.saturating_sub(48));
}

fn render_file_listing(info: &BootInfo, disk: Option<RootInfo>,
                       selection: usize, directory: u32) {
    let (x, y, width, height) = window_rect(info);
    let radius = if WINDOW_MAXIMIZED.load(Ordering::Relaxed) { 0 } else { 16 };
    rounded_rect(info, x + 2, y + 50, width - 4, height - 52, radius, [248, 250, 255], 255);
    fill_rect(info, x + 2, y + 50, width - 4, 24, [248, 250, 255]);
    let side = files_sidebar_width(width);
    if side > 0 {
        draw_files_sidebar(info, x, y, side, height, radius, disk, directory == 0);
    }
    draw_file_list(info, x + side, y, width - side, height, disk, selection, directory);
}

fn render_file_view(info: &BootInfo, file: FileEntry, data: &[u8]) {
    let (x, y, width, height) = window_rect(info);
    let radius = if WINDOW_MAXIMIZED.load(Ordering::Relaxed) { 0 } else { 16 };
    rounded_rect(info, x + 2, y + 50, width - 4, height - 52, radius, [244, 248, 255], 255);
    fill_rect(info, x + 2, y + 50, width - 4, 24, [244, 248, 255]);

    // Clean top bar with clickable "< Back" pill and filename breadcrumb
    rounded_rect(info, x + 22, y + 60, 72, 28, 12, [224, 236, 255], 255);
    draw_text(info, x + 32, y + 64, "< Back", 1, [36, 86, 178]);

    let mut name = [0u8; 13];
    let mut len = 0usize;
    for &letter in &file.name[..8] {
        if letter != b' ' { name[len] = letter; len += 1; }
    }
    name[len] = b'.'; len += 1;
    for &letter in &file.name[8..11] {
        if letter != b' ' { name[len] = letter; len += 1; }
    }
    rounded_rect(info, x + 104, y + 60, width.saturating_sub(126), 28, 12, [238, 243, 252], 255);
    draw_text(info, x + 118, y + 64,
              core::str::from_utf8(&name[..len]).unwrap_or("TEXT"), 1, [36, 56, 96]);

    // Paper card for document text
    rounded_rect(info, x + 22, y + 98, width.saturating_sub(44), height.saturating_sub(116),
                 12, [255, 255, 255], 255);
    let mut column_px = 0usize;
    let mut row = 0usize;
    let max_rows = height.saturating_sub(148) / 18;
    for &byte in data {
        if byte == b'\r' { continue; }
        if byte == b'\n' { column_px = 0; row += 1; continue; }
        if row >= max_rows { break; }
        if column_px >= width.saturating_sub(96) { column_px = 0; row += 1; }
        if (32..=126).contains(&byte) {
            let letter = [byte];
            if let Ok(text) = core::str::from_utf8(&letter) {
                draw_text(info, x + 38 + column_px, y + 114 + row * 18,
                          text, 1, [37, 56, 98]);
            }
            column_px += char_advance(byte, 1);
        }
    }
}

fn format_u32(mut n: u32, buf: &mut [u8; 16]) -> usize {
    if n == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 16];
    let mut len = 0usize;
    while n > 0 && len < 16 {
        tmp[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    for i in 0..len {
        buf[i] = tmp[len - 1 - i];
    }
    len
}

fn draw_size_bytes(info: &BootInfo, x: usize, y: usize, size: u32) {
    let mut out = [0u8; 20];
    let mut tmp = [0u8; 16];
    let len = if size >= 1024 {
        let kb = size / 1024;
        let tenth = ((size % 1024) * 10) / 1024;
        let n = format_u32(kb, &mut tmp);
        out[..n].copy_from_slice(&tmp[..n]);
        out[n] = b'.';
        out[n + 1] = b'0' + tenth as u8;
        out[n + 2] = b' ';
        out[n + 3] = b'K';
        out[n + 4] = b'B';
        n + 5
    } else {
        let n = format_u32(size, &mut tmp);
        out[..n].copy_from_slice(&tmp[..n]);
        out[n] = b' ';
        out[n + 1] = b'B';
        n + 2
    };
    if let Ok(text) = core::str::from_utf8(&out[..len]) {
        draw_text(info, x, y, text, 1, [100, 119, 153]);
    }
}

fn scan_to_ascii(scan: u8, shift: bool) -> Option<u8> {
    let ch = if shift {
        match scan {
            0x02 => b'!', 0x03 => b'@', 0x04 => b'#', 0x05 => b'$',
            0x06 => b'%', 0x07 => b'^', 0x08 => b'&', 0x09 => b'*',
            0x0a => b'(', 0x0b => b')', 0x0c => b'_', 0x0d => b'+',
            0x10 => b'Q', 0x11 => b'W', 0x12 => b'E', 0x13 => b'R',
            0x14 => b'T', 0x15 => b'Y', 0x16 => b'U', 0x17 => b'I',
            0x18 => b'O', 0x19 => b'P', 0x1a => b'{', 0x1b => b'}',
            0x1e => b'A', 0x1f => b'S', 0x20 => b'D', 0x21 => b'F',
            0x22 => b'G', 0x23 => b'H', 0x24 => b'J', 0x25 => b'K',
            0x26 => b'L', 0x27 => b':', 0x28 => b'"', 0x29 => b'~',
            0x2b => b'|', 0x2c => b'Z', 0x2d => b'X', 0x2e => b'C',
            0x2f => b'V', 0x30 => b'B', 0x31 => b'N', 0x32 => b'M',
            0x33 => b'<', 0x34 => b'>', 0x35 => b'?', 0x39 => b' ',
            _ => return None,
        }
    } else {
        match scan {
            0x02 => b'1', 0x03 => b'2', 0x04 => b'3', 0x05 => b'4',
            0x06 => b'5', 0x07 => b'6', 0x08 => b'7', 0x09 => b'8',
            0x0a => b'9', 0x0b => b'0', 0x0c => b'-', 0x0d => b'=',
            0x10 => b'q', 0x11 => b'w', 0x12 => b'e', 0x13 => b'r',
            0x14 => b't', 0x15 => b'y', 0x16 => b'u', 0x17 => b'i',
            0x18 => b'o', 0x19 => b'p', 0x1a => b'[', 0x1b => b']',
            0x1e => b'a', 0x1f => b's', 0x20 => b'd', 0x21 => b'f',
            0x22 => b'g', 0x23 => b'h', 0x24 => b'j', 0x25 => b'k',
            0x26 => b'l', 0x27 => b';', 0x28 => b'\'', 0x29 => b'`',
            0x2b => b'\\', 0x2c => b'z', 0x2d => b'x', 0x2e => b'c',
            0x2f => b'v', 0x30 => b'b', 0x31 => b'n', 0x32 => b'm',
            0x33 => b',', 0x34 => b'.', 0x35 => b'/', 0x39 => b' ',
            _ => return None,
        }
    };
    Some(ch)
}

fn terminal_append(buf: &mut [u8], len: &mut usize, data: &[u8]) {
    if data.len() >= buf.len() {
        let start = data.len() - buf.len();
        buf.copy_from_slice(&data[start..]);
        *len = buf.len();
        return;
    }
    if *len + data.len() > buf.len() {
        let drop_need = *len + data.len() - buf.len();
        let mut cut = drop_need;
        while cut < *len && buf[cut] != b'\n' {
            cut += 1;
        }
        if cut < *len {
            cut += 1;
        } else {
            cut = drop_need;
        }
        buf.copy_within(cut..*len, 0);
        *len -= cut;
    }
    buf[*len..*len + data.len()].copy_from_slice(data);
    *len += data.len();
}

fn terminal_command(disk: Option<RootInfo>, info: &BootInfo, line: &[u8], output: &mut [u8]) -> usize {
    if line == b"help" {
        return copy_output(
            output,
            b"Commands: ls, cat FILE, clear, pwd, whoami, groups, uname, echo TEXT,\n          date, uptime, neofetch, mem, ver, reboot, poweroff",
        );
    }
    if line == b"ver" || line == b"uname" || line == b"uname -a" {
        let mut len = copy_output(output, b"AOS ");
        let mut preview = [0u8; 32];
        len += copy_output(&mut output[len..], update::running_label(&mut preview).as_bytes());
        len += copy_output(&mut output[len..], b" x86_64 UEFI freestanding-rust");
        return len;
    }
    if line == b"groups" {
        return copy_output(output, if oobe::is_admin() { b"administrators users" } else { b"users" });
    }
    if line == b"whoami" {
        let mut login = [0u8; 40];
        let n = oobe::login(&mut login);
        let at = login[..n].iter().position(|&b| b == b'@').unwrap_or(n);
        return copy_output(output, &login[..at]);
    }
    if line == b"pwd" {
        return copy_output(output, b"/home/user");
    }
    if line == b"mem" {
        return copy_output(output, b"Identity paging (4 GB), RAM compositor, Ring-3 runtime active.");
    }
    if let Some(rest) = line.strip_prefix(b"echo ") {
        return copy_output(output, rest);
    }
    if line == b"echo" {
        return 0;
    }
    if line == b"uptime" {
        let secs = (TICKS.load(Ordering::Relaxed) / 100) as u32;
        let mut tmp = [0u8; 16];
        let n = format_u32(secs, &mut tmp);
        let mut len = 0usize;
        len += copy_output(&mut output[len..], b"up ");
        len += copy_output(&mut output[len..], &tmp[..n]);
        len += copy_output(&mut output[len..], b" seconds");
        return len;
    }
    if line == b"date" && !drivers::installed(drivers::CLOCK) {
        return copy_output(output, b"date: no clock driver installed");
    }
    if line == b"date" {
        let (hour, minute, day, month, year) = read_clock();
        let text = [
            b'2', b'0', b'0' + year / 10, b'0' + year % 10, b'-',
            b'0' + month / 10, b'0' + month % 10, b'-',
            b'0' + day / 10, b'0' + day % 10, b' ',
            b'0' + hour / 10, b'0' + hour % 10, b':',
            b'0' + minute / 10, b'0' + minute % 10,
        ];
        return copy_output(output, &text);
    }
    if line == b"neofetch" || line == b"fetch" {
        let mut tmp = [0u8; 16];
        let mut len = 0usize;
        let mut login = [0u8; 40];
        let n = oobe::login(&mut login);
        len += copy_output(&mut output[len..], &login[..n]);
        len += copy_output(&mut output[len..], b"\n--------\nOS: AOS 64-bit UEFI (Rust)\nKernel: Freestanding x86_64\nDisplay: ");
        let nw = format_u32(info.width as u32, &mut tmp);
        len += copy_output(&mut output[len..], &tmp[..nw]);
        len += copy_output(&mut output[len..], b"x");
        let nh = format_u32(info.height as u32, &mut tmp);
        len += copy_output(&mut output[len..], &tmp[..nh]);
        len += copy_output(&mut output[len..], b" (32-bit RAM compositor + frosted glass)\nShell: aos-sh\nUptime: ");
        let secs = (TICKS.load(Ordering::Relaxed) / 100) as u32;
        let ns = format_u32(secs, &mut tmp);
        len += copy_output(&mut output[len..], &tmp[..ns]);
        len += copy_output(&mut output[len..], b"s");
        return len;
    }
    if line == b"dir" || line == b"ls" || line == b"ls -la" || line == b"ls -l" {
        let Some(root) = disk else { return copy_output(output, b"No disk"); };
        let mut length = 0usize;
        for index in 0..root.entries {
            let Some(file) = file_at(root, index) else { break };
            for &byte in &file.name[..8] {
                if byte != b' ' && length < output.len() { output[length] = byte; length += 1; }
            }
            if file.name[8] != b' ' && length < output.len() {
                output[length] = b'.'; length += 1;
                for &byte in &file.name[8..11] {
                    if byte != b' ' && length < output.len() { output[length] = byte; length += 1; }
                }
            }
            if file.attributes & 0x10 != 0 && length < output.len() {
                output[length] = b'/';
                length += 1;
            }
            if length < output.len() { output[length] = b'\n'; length += 1; }
        }
        return length;
    }
    if let Some(arg) = line.strip_prefix(b"type ").or_else(|| line.strip_prefix(b"cat ")) {
        let Some(root) = disk else { return copy_output(output, b"No disk"); };
        let mut name = [b' '; 11];
        let mut part = 0usize;
        let mut index = 0usize;
        for &byte in arg {
            if byte == b'.' { part = 1; index = 0; continue; }
            let max = if part == 0 { 8 } else { 3 };
            if index >= max { return copy_output(output, b"cat: invalid file name"); }
            name[part * 8 + index] = byte.to_ascii_uppercase();
            index += 1;
        }
        if let Some(file) = find_file(root, &name) {
            return read_file(root, file, output);
        }
        return copy_output(output, b"cat: No such file or directory");
    }
    let mut len = copy_output(output, b"aos-sh: command not found: ");
    len += copy_output(&mut output[len..], line);
    len
}

fn copy_output(output: &mut [u8], source: &[u8]) -> usize {
    let length = output.len().min(source.len());
    output[..length].copy_from_slice(&source[..length]);
    length
}

fn bridge_serial_init() {
    const PORT: u16 = 0x2f8;
    outb(PORT + 1, 0);
    outb(PORT + 3, 0x80);
    outb(PORT, 1);
    outb(PORT + 1, 0);
    outb(PORT + 3, 3);
    outb(PORT + 2, 0xc7);
    outb(PORT + 4, 0x0b);
}

fn bridge_byte_timeout(timeout: u64) -> Option<u8> {
    const PORT: u16 = 0x2f8;
    let start = TICKS.load(Ordering::Relaxed);
    while TICKS.load(Ordering::Relaxed).wrapping_sub(start) < timeout {
        if inb(PORT + 5) & 1 != 0 { return Some(inb(PORT)); }
    }
    None
}

fn bridge_fetch_timeout(request: &[u8], output: &mut [u8], first_timeout: u64) -> Option<usize> {
    const PORT: u16 = 0x2f8;
    if !drivers::installed(drivers::BRIDGE) { return None; }
    // No UART at COM2 reads back 0xFF: fail at once instead of spinning.
    if inb(PORT + 5) == 0xff { return None; }
    for _ in 0..4096 {
        if inb(PORT + 5) & 1 == 0 { break; }
        let _ = inb(PORT);
    }
    for &byte in request {
        let start = TICKS.load(Ordering::Relaxed);
        while inb(PORT + 5) & 0x20 == 0 {
            if TICKS.load(Ordering::Relaxed).wrapping_sub(start) > 200 { return None; }
        }
        outb(PORT, byte);
    }
    if bridge_byte_timeout(first_timeout)? != b'K' { return None; }
    let low = bridge_byte_timeout(200)?;
    let high = bridge_byte_timeout(200)?;
    let length = u16::from_le_bytes([low, high]) as usize;
    if length > output.len() { return None; }
    let mut sum = 0u16;
    for slot in &mut output[..length] {
        *slot = bridge_byte_timeout(200)?;
        sum = sum.wrapping_add(*slot as u16);
    }
    let expected = u16::from_le_bytes([bridge_byte_timeout(200)?, bridge_byte_timeout(200)?]);
    (sum == expected).then_some(length)
}

fn draw_linux_prompt_width() -> usize {
    let mut login = [0u8; 40];
    let n = oobe::login(&mut login);
    text_width(core::str::from_utf8(&login[..n]).unwrap_or("user@aos"), 1) + text_width(":~$ ", 1)
}

fn draw_linux_prompt(info: &BootInfo, x: usize, y: usize) -> usize {
    let mut pen = x;
    let mut login = [0u8; 40];
    let n = oobe::login(&mut login);
    let login = core::str::from_utf8(&login[..n]).unwrap_or("user@aos");
    draw_text(info, pen, y, login, 1, [82, 232, 148]);
    pen += text_width(login, 1);
    draw_text(info, pen, y, ":", 1, [160, 176, 204]);
    pen += text_width(":", 1);
    draw_text(info, pen, y, "~", 1, [104, 188, 255]);
    pen += text_width("~", 1);
    draw_text(info, pen, y, "$ ", 1, [235, 242, 255]);
    pen += text_width("$ ", 1);
    pen
}

fn render_terminal(info: &BootInfo, output: &[u8], input: &[u8]) {
    let (x, y, width, height) = window_rect(info);
    let tx = x + 14;
    let ty = y + 60;
    let tw = width.saturating_sub(28);
    let th = height.saturating_sub(74);
    rounded_rect(info, tx, ty, tw, th, 12, [16, 20, 32], 255);

    let max_col = tw.saturating_sub(32);
    let line_h = 18usize;
    let max_rows = th.saturating_sub(44) / line_h;

    // Count total visual rows so we auto-scroll to the bottom like a real Linux terminal.
    let mut total_rows = 0usize;
    {
        let mut col_px = 0usize;
        let mut line_nonempty = false;
        for &byte in output {
            if byte == b'\r' { continue; }
            if byte == b'\n' {
                total_rows += 1;
                col_px = 0;
                line_nonempty = false;
                continue;
            }
            let adv = char_advance(byte, 1);
            if col_px + adv > max_col {
                total_rows += 1;
                col_px = 0;
            }
            col_px += adv;
            line_nonempty = true;
        }
        if line_nonempty {
            total_rows += 1;
        }
    }
    let skip_rows = total_rows.saturating_sub(max_rows);

    let mut cur_row = 0usize;
    let mut drawn_rows = 0usize;
    let mut idx = 0usize;
    while idx < output.len() {
        let mut end = idx;
        while end < output.len() && output[end] != b'\n' {
            end += 1;
        }
        let line = &output[idx..end];
        let prompt_prefix = b"\x01";
        let is_prompt = line.starts_with(prompt_prefix);

        let mut col_px = 0usize;
        if is_prompt {
            if cur_row >= skip_rows && drawn_rows < max_rows {
                let ry = ty + 14 + drawn_rows * line_h;
                let pen = draw_linux_prompt(info, tx + 16, ry);
                col_px = pen - (tx + 16);
            } else {
                col_px = draw_linux_prompt_width();
            }
        }
        let content = if is_prompt { &line[prompt_prefix.len()..] } else { line };
        let mut first_row_of_line = true;
        for &byte in content {
            if byte == b'\r' { continue; }
            let adv = char_advance(byte, 1);
            if col_px + adv > max_col {
                if cur_row >= skip_rows && drawn_rows < max_rows {
                    drawn_rows += 1;
                }
                cur_row += 1;
                col_px = 0;
                first_row_of_line = false;
            }
            if cur_row >= skip_rows && drawn_rows < max_rows && (32..=126).contains(&byte) {
                let ry = ty + 14 + drawn_rows * line_h;
                let col = if is_prompt && first_row_of_line {
                    [236, 244, 255]
                } else {
                    [198, 214, 238]
                };
                if let Ok(value) = core::str::from_utf8(&[byte]) {
                    draw_text(info, tx + 16 + col_px, ry, value, 1, col);
                }
            }
            col_px += adv;
        }
        if cur_row >= skip_rows && drawn_rows < max_rows {
            drawn_rows += 1;
        }
        cur_row += 1;
        idx = if end < output.len() { end + 1 } else { end };
    }

    // Active Linux prompt line at bottom (immediately after last output row)
    let prompt_y = ty + 14 + drawn_rows.min(max_rows) * line_h;
    let mut input_x = draw_linux_prompt(info, tx + 16, prompt_y);
    let max_input_x = tx + tw.saturating_sub(24);
    for &byte in input {
        let adv = char_advance(byte, 1);
        if input_x + adv > max_input_x { break; }
        if let Ok(value) = core::str::from_utf8(&[byte]) {
            draw_text(info, input_x, prompt_y, value, 1, [242, 248, 255]);
        }
        input_x += adv;
    }
    // Crisp Linux block cursor
    rounded_rect(info, input_x + 1, prompt_y + 2, 8, 15, 2, [104, 188, 255], 220);
}

static mut START_EMBLEM_INK: [[u8; 4]; 1600] = [[0; 4]; 1600];
static START_EMBLEM_READY: AtomicBool = AtomicBool::new(false);

fn draw_start_emblem(info: &BootInfo, x: usize, y: usize) {
    const A: &[(i32, i32)] = &[(16, 3), (24, 3), (38, 37), (29, 37),
        (25, 27), (15, 27), (11, 37), (2, 37)];
    const COUNTER: &[(i32, i32)] = &[(20, 12), (16, 22), (24, 22)];
    const BOLT: &[(i32, i32)] = &[(29, 13), (15, 25), (22, 25),
        (15, 36), (32, 21), (24, 21)];
    const SPARK: &[(i32, i32)] = &[(8, 2), (3, 10), (7, 10),
        (4, 17), (13, 7), (8, 7)];
    if !START_EMBLEM_READY.load(Ordering::Relaxed) {
        for row in 0..40 {
            for col in 0..40 {
                let body = cursor_coverage(col, row, A, 0, 0)
                    .saturating_sub(cursor_coverage(col, row, COUNTER, 0, 0));
                let halo = [(-1, 0), (1, 0), (0, -1), (0, 1)].into_iter()
                    .map(|(dx, dy)| cursor_coverage(col, row, BOLT, dx, dy))
                    .max().unwrap_or(0) / 3;
                let bolt = cursor_coverage(col, row, BOLT, 0, 0);
                let spark = cursor_coverage(col, row, SPARK, 0, 0);
                unsafe { START_EMBLEM_INK[row * 40 + col] = [body, halo, bolt, spark]; }
            }
        }
        START_EMBLEM_READY.store(true, Ordering::Relaxed);
    }
    for row in 0..40 {
        for col in 0..40 {
            let ink = unsafe { START_EMBLEM_INK[row * 40 + col] };
            for (alpha, colour) in ink.into_iter().zip(
                [[12, 17, 27], [47, 145, 255], [25, 133, 255], [62, 184, 255]]) {
                if alpha != 0 { blend_pixel(info, x + col, y + row, colour, alpha); }
            }
        }
    }
}

fn render_taskbar(info: &BootInfo, selected: usize) {
    let y = info.height - TASKBAR_BUFFER_HEIGHT;
    paint_wallpaper_region(info, 0, y, info.width, TASKBAR_BUFFER_HEIGHT);
    // Frosted acrylic glass taskbar over the cached wallpaper.
    frosted_glass_rounded_rect(info, 0, y, info.width, TASKBAR_BUFFER_HEIGHT,
                               0, [244, 248, 255], 178, 9);
    blend_hline(info, 0, y, info.width, [255, 255, 255], 195);
    let start_x = taskbar_start_x(info);
    if START_OPEN.load(Ordering::Relaxed) {
        rounded_rect(info, start_x + 3, y + 4, 50, 48, 12, [255, 255, 255], 205);
    }
    draw_start_emblem(info, start_x + 8, y + 8);
    let apps_x = taskbar_apps_x(info);
    fill_rect(info, apps_x - TASKBAR_GAP / 2 - 1, y + 14, 1, 28, [196, 208, 230]);
    TASKBAR_FOCUS.store((selected * TASKBAR_TILE) as u64, Ordering::Relaxed);
    for (slot, &app_id) in TASKBAR_APPS.iter().enumerate() {
        let left = apps_x + slot * TASKBAR_TILE;
        if app_id == selected {
            rounded_rect(info, left + 2, y + 3, TASKBAR_TILE - 4, 50, 14, [255, 255, 255], 215);
        }
        rounded_rect(info, left + 6, y + 5, 44, 44, 12, APP_COLOURS[app_id], 255);
        rounded_rect(info, left + 10, y + 8, 36, 10, 5, [255, 255, 255], 42);
        draw_app_symbol(info, app_id, left + 4, y + 3, APP_COLOURS[app_id]);
        if app_id == SHELL_ACTIVE.load(Ordering::Relaxed) && WINDOW_VISIBLE.load(Ordering::Relaxed) {
            rounded_rect(info, left + 16, info.height - 4, 24, 3, 1, [90, 108, 215], 255);
        }
    }
    if !drivers::installed(drivers::CLOCK) {
        mark_dirty(0, y, info.width, TASKBAR_BUFFER_HEIGHT);
        return;
    }
    let (hour, minute, day, month, year) = read_clock();
    let clock = [b'0' + hour / 10, b'0' + hour % 10, b':',
                 b'0' + minute / 10, b'0' + minute % 10];
    let date = [b'0' + day / 10, b'0' + day % 10, b'/',
                b'0' + month / 10, b'0' + month % 10, b'/',
                b'2', b'0', b'0' + year / 10, b'0' + year % 10];
    if let Ok(clock) = core::str::from_utf8(&clock) {
        draw_text(info, info.width - 65, y + 8, clock, 1, [46, 64, 100]);
    }
    if let Ok(date) = core::str::from_utf8(&date) {
        draw_text(info, info.width - 91, y + 29, date, 1, [89, 111, 152]);
    }
    fill_rect(info, info.width - 5, y + 8, 1, 40, [185, 199, 225]);
    mark_dirty(0, y, info.width, TASKBAR_BUFFER_HEIGHT);
}

const START_APPS: [usize; 7] = [0, 7, 3, 5, 2, 8, 9];

/// Install AOS is only offered while running live from the boot media.
fn start_app_visible(app: usize) -> bool {
    app != 9 || USE_RAM_DISK.load(Ordering::Relaxed)
}
const START_PINS: [usize; 6] = [7, 2, 0, 5, 3, 8];

/// A name short enough for a pinned tile.
fn pin_label(app: usize) -> &'static str {
    if app == 2 { "Health" } else { LABELS[app] }
}

fn start_matches(app: usize, query: &[u8]) -> bool {
    let matches = |name: &str| name.as_bytes().windows(query.len()).any(|part|
        part.iter().zip(query).all(|(a, b)| a.to_ascii_lowercase() == b.to_ascii_lowercase()));
    query.is_empty() || matches(LABELS[app]) || (app == 9 && matches("Setup"))
}

fn start_app_at(query: &[u8], index: usize) -> Option<usize> {
    START_APPS.into_iter().filter(|&app| start_app_visible(app) && start_matches(app, query)).nth(index)
}

fn start_app_count(query: &[u8]) -> usize {
    START_APPS.into_iter().filter(|&app| start_app_visible(app) && start_matches(app, query)).count()
}

fn start_menu_rect(info: &BootInfo) -> (usize, usize, usize, usize) {
    let height = 572.min(info.height - TASKBAR_BUFFER_HEIGHT - 16);
    let width = 540.min(info.width);
    // Centred above the centred taskbar.
    ((info.width - width) / 2, info.height - TASKBAR_BUFFER_HEIGHT - height, width, height)
}

fn render_start_menu(info: &BootInfo, query: &[u8], selection: usize) {
    let (x, y, width, height) = start_menu_rect(info);
    let origin_y = y.saturating_sub(8);
    let region_width = (width + 16).min(info.width).min(START_BACKING_SIDE);
    let region_height = (height + y - origin_y).min(info.height - origin_y).min(START_BACKING_SIDE);
    let capture = !START_BACKING_VALID.swap(true, Ordering::Relaxed);
    let bb = BACKBUFFER_PTR.load(Ordering::Relaxed) as *mut u32;
    let sb = START_BG_PTR.load(Ordering::Relaxed) as *mut u32;
    if !bb.is_null() && !sb.is_null() {
        for row in 0..region_height {
            let bb_off = (origin_y + row) * info.width + x;
            let sb_off = row * START_BACKING_SIDE;
            unsafe {
                if capture {
                    copy_nonoverlapping(bb.add(bb_off), sb.add(sb_off), region_width);
                } else {
                    copy_nonoverlapping(sb.add(sb_off), bb.add(bb_off), region_width);
                }
            }
        }
    }
    // Feathered shadow + true frosted glass Start menu panel.
    rounded_rect(info, x + 2, y.saturating_sub(8), width + 14, height + 8, 28,
                 [16, 28, 72], 18);
    rounded_rect(info, x + 2, y.saturating_sub(4), width + 9, height + 4, 25,
                 [18, 32, 78], 24);
    frosted_glass_rounded_rect(info, x, y, width, height, 22, [238, 244, 255], 195, 10);
    draw_start_emblem(info, x + 22, y + 8);
    draw_text(info, x + 76, y + 16, "AOS Start", 2, [46, 64, 100]);
    rounded_rect(info, x + 20, y + 62, width - 40, 36, 18, [255, 255, 255], 235);
    let text = core::str::from_utf8(query).unwrap_or("");
    if query.is_empty() {
        draw_text(info, x + 37, y + 70, "Search applications", 1, [79, 98, 126]);
    } else {
        draw_text(info, x + 34, y + 70, text, 1, [29, 48, 78]);
    }
    if START_CARET.load(Ordering::Relaxed) {
        let caret_x = if query.is_empty() { x + 33 } else { x + 35 + text_width(text, 1) };
        fill_rect(info, caret_x, y + 70, 2, 18, [36, 86, 178]);
    }
    let count = start_app_count(query);
    for row in 0..count {
        let app = start_app_at(query, row).unwrap();
        let top = y + 112 + row * 48;
        if row == selection { rounded_rect(info, x + 12, top, 294, 48, 14, [216, 229, 250], 230); }
        rounded_rect(info, x + 22, top + 2, 44, 44, 12, APP_COLOURS[app], 255);
        draw_app_symbol(info, app, x + 20, top, APP_COLOURS[app]);
        draw_text(info, x + 82, top + 9, LABELS[app], 2, [33, 52, 88]);
    }
    if count == 0 { draw_text(info, x + 26, y + 126, "No apps found", 1, [89, 111, 152]); }
    draw_text(info, x + 330, y + 118, "Pinned", 1, [89, 111, 152]);
    for (index, app) in START_PINS.into_iter().enumerate() {
        let left = x + 330 + index % 2 * 96;
        let top = y + 150 + index / 2 * 106;
        rounded_rect(info, left, top, 88, 96, 16, [255, 255, 255], 165);
        rounded_rect(info, left + 20, top + 8, 48, 48, 13, APP_COLOURS[app], 255);
        draw_app_symbol(info, app, left + 20, top + 8, APP_COLOURS[app]);
        let text_x = left + 88usize.saturating_sub(text_width(pin_label(app), 1)) / 2;
        draw_text(info, text_x, top + 66, pin_label(app), 1, [46, 64, 100]);
    }
    blend_hline(info, x + 20, y + height - 58, width - 40, [190, 206, 235], 180);
    let profile = oobe::profile();
    if profile.set {
        draw_text(info, x + 24, y + height - 47, profile.user(), 1, [46, 64, 100]);
        draw_text(info, x + 24, y + height - 27, profile.role_name(), 1, [89, 111, 152]);
    } else {
        draw_text(info, x + 24, y + height - 37, "Local session", 1, [89, 111, 152]);
    }
    rounded_rect(info, x + width - 148, y + height - 51, 44, 44, 12, APP_COLOURS[6], 255);
    draw_app_symbol(info, 6, x + width - 150, y + height - 53, APP_COLOURS[6]);
    draw_text(info, x + width - 96, y + height - 37, "Power", 1, [46, 64, 100]);
    if START_POWER_OPEN.load(Ordering::Relaxed) {
        let px = x + width - 196;
        let py = y + height - 154;
        // Soft drop shadow + crisp native Power popover card inside Start
        rounded_rect(info, px.saturating_sub(4), py.saturating_sub(2), 188, 98, 16, [18, 32, 76], 26);
        rounded_rect(info, px, py, 180, 92, 14, [250, 252, 255], 248);
        // Row 1: Shut Down
        rounded_rect(info, px + 8, py + 8, 164, 36, 10, [252, 236, 239], 255);
        circle(info, px + 26, py + 26, 9, [224, 72, 92], 255);
        circle(info, px + 26, py + 26, 6, [252, 236, 239], 255);
        fill_rect(info, px + 25, py + 15, 2, 9, [224, 72, 92]);
        draw_text(info, px + 44, py + 17, "Shut Down", 1, [148, 34, 52]);
        // Row 2: Restart
        rounded_rect(info, px + 8, py + 48, 164, 36, 10, [232, 243, 255], 255);
        circle(info, px + 26, py + 66, 9, [44, 136, 238], 255);
        circle(info, px + 26, py + 66, 6, [232, 243, 255], 255);
        fill_rect(info, px + 26, py + 56, 10, 8, [232, 243, 255]);
        fill_rect(info, px + 26, py + 56, 7, 3, [44, 136, 238]);
        fill_rect(info, px + 30, py + 56, 3, 7, [44, 136, 238]);
        draw_text(info, px + 44, py + 57, "Restart", 1, [30, 82, 162]);
    }
    mark_dirty(x, origin_y, region_width, region_height);
}

/// The local time in the region chosen in the OOBE (the hardware clock holds UTC).
fn read_clock() -> (u8, u8, u8, u8, u8) {
    oobe::local_time(read_rtc())
}

fn read_rtc() -> (u8, u8, u8, u8, u8) {
    let read = |register: u8| { outb(0x70, register); inb(0x71) };
    // Take a stable RTC sample outside its update window.
    for _ in 0..1000 { if read(0x0a) & 0x80 == 0 { break; } }
    let mode = read(0x0b);
    let raw_hour = read(4);
    let convert = |value: u8| if mode & 4 != 0 { value }
                              else { (value >> 4) * 10 + (value & 15) };
    let mut hour = convert(raw_hour & 0x7f);
    if mode & 2 == 0 { hour = hour % 12 + if raw_hour & 0x80 != 0 { 12 } else { 0 }; }
    (hour, convert(read(2)), convert(read(7)), convert(read(8)), convert(read(9)))
}

fn draw_app_symbol(info: &BootInfo, app: usize, x: usize, y: usize,
                   background: [u8; 3]) {
    const WHITE: [u8; 3] = [255, 255, 255];
    match app {
        0 => { // Files: folder
            rounded_rect(info, x + 10, y + 12, 17, 10, 3, WHITE, 235);
            rounded_rect(info, x + 8, y + 18, 32, 22, 5, WHITE, 255);
            fill_rect(info, x + 11, y + 22, 26, 2, [195, 222, 255]);
        }
        2 => { // System Health: a pulse line across a card
            rounded_rect(info, x + 8, y + 10, 32, 28, 6, WHITE, 255);
            const PULSE: [(usize, usize); 7] =
                [(11, 25), (18, 25), (21, 17), (26, 33), (30, 21), (33, 25), (37, 25)];
            for pair in PULSE.windows(2) {
                let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
                for step in 0..=12 {
                    let px = x0 * (12 - step) / 12 + x1 * step / 12;
                    let py = y0 * (12 - step) / 12 + y1 * step / 12;
                    fill_rect(info, x + px - 1, y + py - 1, 3, 3, background);
                }
            }
        }
        3 => { // Terminal: prompt in a screen
            rounded_rect(info, x + 7, y + 10, 34, 28, 5, [14, 26, 50], 255);
            draw_text(info, x + 12, y + 10, ">", 2, WHITE);
            rounded_rect(info, x + 26, y + 30, 10, 2, 1, WHITE, 255);
        }
        5 => { // ADisk: a disk split into partitions
            rounded_rect(info, x + 7, y + 14, 34, 22, 5, WHITE, 255);
            fill_rect(info, x + 21, y + 14, 2, 22, background);
            fill_rect(info, x + 31, y + 14, 2, 22, background);
            rounded_rect(info, x + 11, y + 29, 5, 3, 1, background, 255);
        }
        6 => { // Power: broken ring and switch
            circle(info, x + 24, y + 25, 13, WHITE, 255);
            circle(info, x + 24, y + 25, 9, background, 255);
            fill_rect(info, x + 19, y + 9, 10, 13, background);
            rounded_rect(info, x + 22, y + 8, 4, 18, 2, WHITE, 255);
        }
        7 => { // Write: page and ink lines
            rounded_rect(info, x + 11, y + 7, 27, 35, 4, WHITE, 255);
            rounded_rect(info, x + 15, y + 17, 17, 2, 1, [154, 181, 235], 255);
            rounded_rect(info, x + 15, y + 23, 17, 2, 1, [154, 181, 235], 255);
            rounded_rect(info, x + 15, y + 29, 12, 2, 1, [154, 181, 235], 255);
            rounded_rect(info, x + 30, y + 28, 4, 12, 2, background, 255);
        }
        8 => { // Update: two chasing arrows round a ring
            circle(info, x + 24, y + 24, 13, WHITE, 255);
            circle(info, x + 24, y + 24, 9, background, 255);
            fill_rect(info, x + 30, y + 8, 12, 14, background);
            fill_rect(info, x + 6, y + 26, 12, 14, background);
            for step in 0..5 {
                fill_rect(info, x + 33 - step, y + 15 - step, 2 * step + 2, 2, WHITE);
                fill_rect(info, x + 11 - step, y + 31 + step, 2 * step + 2, 2, WHITE);
            }
        }
        9 => { // Install AOS: a disk with a downward arrow
            rounded_rect(info, x + 9, y + 28, 30, 13, 4, WHITE, 255);
            circle(info, x + 33, y + 34, 2, background, 255);
            rounded_rect(info, x + 22, y + 7, 4, 15, 2, WHITE, 255);
            for step in 0..7 {
                fill_rect(info, x + 18 + step, y + 17 + step, 12 - 2 * step, 2, WHITE);
            }
        }
        _ => {}
    }
}

fn stroke_rect(info: &BootInfo, x: usize, y: usize, width: usize,
                height: usize, colour: [u8; 3]) {
    fill_rect(info, x, y, width, 1, colour);
    fill_rect(info, x, y + height - 1, width, 1, colour);
    fill_rect(info, x, y, 1, height, colour);
    fill_rect(info, x + width - 1, y, 1, height, colour);
}

fn render_window_controls(info: &BootInfo, x: usize, y: usize) {
    let colour = [49, 64, 91];
    let centre = x + WINDOW_BUTTON_WIDTH / 2;
    fill_rect(info, centre - 6, y + 24, 12, 2, colour);
    let centre = centre + WINDOW_BUTTON_WIDTH;
    if WINDOW_MAXIMIZED.load(Ordering::Relaxed) {
        stroke_rect(info, centre - 3, y + 17, 11, 11, colour);
        fill_rect(info, centre - 7, y + 21, 11, 11, [235, 242, 252]);
        stroke_rect(info, centre - 7, y + 21, 11, 11, colour);
    } else {
        stroke_rect(info, centre - 6, y + 18, 12, 12, colour);
    }
    let centre = centre + WINDOW_BUTTON_WIDTH;
    for step in 0..12 {
        fill_rect(info, centre - 6 + step, y + 18 + step, 1, 1, colour);
        fill_rect(info, centre + 5 - step, y + 18 + step, 1, 1, colour);
    }
}

fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Totals the firmware memory map: memory AOS can use, and what the boot
/// loader already holds for the kernel, its data and the RAM disk.
fn record_memory(info: &BootInfo) {
    let (mut usable, mut loader) = (0u64, 0u64);
    if info.descriptor_size == 0 { return; }
    for index in 0..info.memory_map_size / info.descriptor_size {
        let base = unsafe { info.memory_map.add(index * info.descriptor_size) };
        let kind = unsafe { read_unaligned(base as *const u32) };
        let pages = unsafe { read_unaligned(base.add(24) as *const u64) };
        if matches!(kind, 1 | 2 | 3 | 4 | 7) { usable += pages; }
        if matches!(kind, 1 | 2) { loader += pages; }
    }
    MEMORY_USABLE_PAGES.store(usable, Ordering::Relaxed);
    MEMORY_LOADER_PAGES.store(loader, Ordering::Relaxed);
}

fn note_pointer(ready: bool, absolute: bool) {
    let kind = if !ready { 0 } else if !absolute { 1 }
               else if usbtablet::active() { 2 } else { 3 };
    POINTER_KIND.store(kind, Ordering::Relaxed);
}

/// The disk's size in bytes (0 when AOS runs live without one), asked of the
/// drive once.
fn disk_size_bytes() -> u64 {
    if !DISK_CHECKED.swap(true, Ordering::Relaxed) {
        let sectors = if ahci::active() || !USE_RAM_DISK.load(Ordering::Relaxed) {
            ata_identify_sectors()
        } else { None };
        DISK_BYTES.store(sectors.unwrap_or(0) as u64 * 512, Ordering::Relaxed);
    }
    DISK_BYTES.load(Ordering::Relaxed)
}

/// A small fixed-size text builder for labels.
struct TextBuf {
    bytes: [u8; 96],
    len: usize,
}

impl TextBuf {
    fn new() -> Self { Self { bytes: [0; 96], len: 0 } }

    fn push(&mut self, text: &[u8]) -> &mut Self {
        for &byte in text {
            if self.len < self.bytes.len() { self.bytes[self.len] = byte; self.len += 1; }
        }
        self
    }

    fn num(&mut self, value: u64) -> &mut Self {
        let mut digits = [0u8; 20];
        let mut count = 0;
        let mut value = value;
        loop {
            digits[count] = b'0' + (value % 10) as u8;
            count += 1;
            value /= 10;
            if value == 0 { break; }
        }
        for index in (0..count).rev() { self.push(&[digits[index]]); }
        self
    }

    fn two(&mut self, value: u64) -> &mut Self {
        if value < 10 { self.push(b"0"); }
        self.num(value)
    }

    /// A byte count as B, KB, MB or GB with one decimal.
    fn size(&mut self, bytes: u64) -> &mut Self {
        if bytes < 1024 { return self.num(bytes).push(b" B"); }
        let (unit, name): (u64, &[u8]) = if bytes < 1 << 20 { (1 << 10, b" KB") }
            else if bytes < 1 << 30 { (1 << 20, b" MB") } else { (1 << 30, b" GB") };
        let tenths = bytes * 10 / unit;
        self.num(tenths / 10).push(b".").num(tenths % 10).push(name)
    }

    fn as_str(&self) -> &str { core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("") }
}

/// Draws text cut down with "..." to fit max_width.
fn draw_text_fit(info: &BootInfo, x: usize, y: usize, text: &str, scale: usize,
                 colour: [u8; 3], max_width: usize) {
    if text_width(text, scale) <= max_width {
        draw_text(info, x, y, text, scale, colour);
        return;
    }
    let room = max_width.saturating_sub(text_width("...", scale));
    let mut end = 0;
    while end < text.len() && text_width(&text[..end + 1], scale) <= room { end += 1; }
    draw_text(info, x, y, &text[..end], scale, colour);
    draw_text(info, x + text_width(&text[..end], scale), y, "...", scale, colour);
}

fn draw_meter(info: &BootInfo, x: usize, y: usize, width: usize, permille: u64, colour: [u8; 3]) {
    rounded_rect(info, x, y, width, 8, 4, [226, 232, 243], 255);
    let filled = (width as u64 * permille.min(1000) / 1000) as usize;
    if filled > 0 { rounded_rect(info, x, y, filled.max(8), 8, 4, colour, 255); }
}

/// The processor's name from CPUID (leaves 0x80000002-4), trimmed.
fn cpu_brand(out: &mut TextBuf) {
    use core::arch::x86_64::__cpuid;
    if __cpuid(0x8000_0000).eax < 0x8000_0004 {
        out.push(b"x86-64 processor");
        return;
    }
    let mut raw = [0u8; 48];
    for (index, leaf) in (0x8000_0002u32..=0x8000_0004).enumerate() {
        let r = __cpuid(leaf);
        for (part, register) in [r.eax, r.ebx, r.ecx, r.edx].into_iter().enumerate() {
            raw[index * 16 + part * 4..][..4].copy_from_slice(&register.to_le_bytes());
        }
    }
    let end = raw.iter().position(|&b| b == 0).unwrap_or(48);
    let mut last = b' ';
    for &byte in raw[..end].iter() {
        let byte = if (0x20..0x7f).contains(&byte) { byte } else { b' ' };
        if byte == b' ' && last == b' ' { continue; }
        out.push(&[byte]);
        last = byte;
    }
    while out.len > 0 && out.bytes[out.len - 1] == b' ' { out.len -= 1; }
}

const HEALTH_GOOD: [u8; 3] = [38, 166, 98];
const HEALTH_WARN: [u8; 3] = [226, 140, 34];
const HEALTH_BAR: [u8; 3] = [64, 138, 240];
const HEALTH_TEXT: [u8; 3] = [33, 50, 86];
const HEALTH_MUTED: [u8; 3] = [100, 118, 150];

fn health_card(info: &BootInfo, x: usize, y: usize, width: usize, height: usize, title: &str) {
    rounded_rect(info, x, y, width, height, 14, [255, 255, 255], 255);
    draw_text(info, x + 16, y + 12, title, 1, HEALTH_MUTED);
}

/// AOS System Health: processor load, memory, storage and device checks,
/// refreshed every second while it is open.
fn render_system_health(info: &BootInfo, disk: Option<RootInfo>) {
    let (x, y, width, height) = window_rect(info);
    let radius = if WINDOW_MAXIMIZED.load(Ordering::Relaxed) { 0 } else { 16 };
    rounded_rect(info, x + 2, y + 50, width - 4, height - 52, radius, [244, 247, 253], 255);
    fill_rect(info, x + 2, y + 50, width - 4, 24, [244, 247, 253]);

    let load = CPU_LOAD.load(Ordering::Relaxed).min(100);
    let usable = MEMORY_USABLE_PAGES.load(Ordering::Relaxed) * 4096;
    let used = ((MEMORY_LOADER_PAGES.load(Ordering::Relaxed)
        + FRAMES_USED.load(Ordering::Relaxed)) * 4096).min(usable);
    let space = disk.and_then(volume_space).filter(|&(total, _)| total > 0);
    let disk_bytes = disk_size_bytes();
    let live = USE_RAM_DISK.load(Ordering::Relaxed);
    let pointer = POINTER_KIND.load(Ordering::Relaxed).min(3);
    let clock = drivers::installed(drivers::CLOCK);

    let mut free_text = TextBuf::new();
    let free_ok = match space {
        Some((total, free)) => { free_text.num(free * 100 / total).push(b"% free"); free * 10 >= total }
        None => { free_text.push(b"Unknown"); false }
    };
    let mut memory_text = TextBuf::new();
    let memory_ok = usable > 0 && used * 10 < usable * 9;
    if usable > 0 { memory_text.num(used * 100 / usable).push(b"% in use"); }
    else { memory_text.push(b"Unknown"); }
    let checks: [(&str, bool, &str); 6] = [
        ("Disk", disk_bytes > 0 || live,
         if disk_bytes > 0 { "Responding" } else if live { "Live session" } else { "Not responding" }),
        ("AOS volume", disk.is_some(), if disk.is_some() { "Mounted" } else { "Not found" }),
        ("Free space", free_ok, free_text.as_str()),
        ("Memory", memory_ok, memory_text.as_str()),
        ("Clock", clock, if clock { "Running" } else { "Not installed" }),
        ("Pointer", pointer != 0,
         ["Not installed", "PS/2 mouse", "USB tablet", "VMware pointer"][pointer]),
    ];

    // Overall status and uptime.
    let problems = checks.iter().filter(|check| !check.1).count() as u64;
    circle(info, x + 36, y + 83, 9, if problems == 0 { HEALTH_GOOD } else { HEALTH_WARN }, 255);
    let mut title = TextBuf::new();
    if problems == 0 { title.push(b"Everything looks good"); }
    else {
        title.num(problems).push(if problems == 1 { b" item needs attention" }
                                 else { b" items need attention" });
    }
    draw_text(info, x + 54, y + 67, title.as_str(), 2, [28, 44, 80]);
    let seconds = TICKS.load(Ordering::Relaxed) / 100;
    let mut uptime = TextBuf::new();
    uptime.push(b"Up ").num(seconds / 3600).push(b":").two(seconds / 60 % 60)
          .push(b":").two(seconds % 60);
    draw_text(info, x + width - 28 - text_width(uptime.as_str(), 1), y + 76,
              uptime.as_str(), 1, HEALTH_MUTED);

    // Processor, memory and storage cards.
    let gap = 16;
    let inner_x = x + 24;
    let inner_w = width.saturating_sub(48);
    let card_w = inner_w.saturating_sub(2 * gap) / 3;
    let card_y = y + 110;
    // Two rows of cards share the window's height.
    let card_h = ((y + height).saturating_sub(card_y + 24 + gap) / 2).max(122);
    let text_w = card_w.saturating_sub(32);
    let mut brand = TextBuf::new();
    cpu_brand(&mut brand);
    let mut busy = TextBuf::new();
    busy.num(load).push(b"% busy");
    let mut memory_used = TextBuf::new();
    memory_used.size(used);
    let mut memory_of = TextBuf::new();
    memory_of.push(b"in use of ").size(usable);
    let mut storage_free = TextBuf::new();
    let mut storage_of = TextBuf::new();
    let volume = if live { "AOS Live (RAM)" } else { "AOS (C:)" };
    let storage_used = match space {
        Some((total, free)) => {
            storage_free.size(free).push(b" free");
            storage_of.push(b"of ").size(total).push(b" on ").push(volume.as_bytes());
            (total - free) * 1000 / total
        }
        None => { storage_free.push(b"No volume"); storage_of.push(volume.as_bytes()); 0 }
    };
    let cards: [(&str, &str, &str, u64, bool); 3] = [
        ("Processor", busy.as_str(), brand.as_str(), load * 10, load < 85),
        ("Memory", memory_used.as_str(), memory_of.as_str(),
         if usable > 0 { used * 1000 / usable } else { 0 }, memory_ok),
        ("Storage", storage_free.as_str(), storage_of.as_str(), storage_used, free_ok || space.is_none()),
    ];
    for (index, (name, value, detail, permille, ok)) in cards.into_iter().enumerate() {
        let cx = inner_x + index * (card_w + gap);
        health_card(info, cx, card_y, card_w, card_h, name);
        draw_text_fit(info, cx + 16, card_y + 32, value, 2, HEALTH_TEXT, text_w);
        draw_text_fit(info, cx + 16, card_y + 68, detail, 1, HEALTH_MUTED, text_w);
        draw_meter(info, cx + 16, card_y + card_h - 28, text_w, permille,
                   if ok { HEALTH_BAR } else { HEALTH_WARN });
    }

    // Health checks, and this device.
    let row_y = card_y + card_h + gap;
    let row_h = card_h;
    let spacing = (row_h.saturating_sub(48) / 3).max(26);
    let checks_w = inner_w.saturating_sub(card_w + gap);
    health_card(info, inner_x, row_y, checks_w, row_h, "Health checks");
    let column_w = checks_w.saturating_sub(32) / 2;
    for (index, (name, ok, status)) in checks.iter().enumerate() {
        let cx = inner_x + 16 + index / 3 * column_w;
        let cy = row_y + 38 + index % 3 * spacing;
        circle(info, cx + 5, cy + 8, 5, if *ok { HEALTH_GOOD } else { HEALTH_WARN }, 255);
        draw_text(info, cx + 18, cy, name, 1, HEALTH_TEXT);
        draw_text_fit(info, cx + 112, cy, status, 1, HEALTH_MUTED, column_w.saturating_sub(120));
    }
    let device_x = inner_x + checks_w + gap;
    health_card(info, device_x, row_y, card_w, row_h, "This device");
    let profile = oobe::profile();
    let mut disk_line = TextBuf::new();
    let mut model = [0u8; 40];
    let model_len = disk_model(&mut model);
    if disk_bytes > 0 {
        disk_line.size(disk_bytes).push(if ahci::active() { b" SATA disk" } else { b" IDE disk" });
    } else { disk_line.push(b"No disk in use"); }
    let mut temperature = TextBuf::new();
    if let Some(degrees) = power::temperature() {
        temperature.push(b"CPU ").num(degrees as u64).push(b" C");
        if let Some(state) = power::state() {
            temperature.push(if state == 0 { b", full speed" } else { b", low power" });
        }
    }
    let mut screen = TextBuf::new();
    screen.push(b"Display ").num(info.width as u64).push(b" x ").num(info.height as u64);
    let lines = [
        if profile.set { profile.device() } else { "This PC" },
        core::str::from_utf8(&model[..model_len]).unwrap_or(""),
        disk_line.as_str(),
        screen.as_str(),
        temperature.as_str(),
    ];
    let line_gap = (row_h.saturating_sub(48) / 5).max(18);
    for (index, line) in lines.iter().filter(|line| !line.is_empty()).enumerate() {
        draw_text_fit(info, device_x + 16, row_y + 36 + index * line_gap, line, 1,
                      if index == 0 { HEALTH_TEXT } else { HEALTH_MUTED }, text_w);
    }
    mark_dirty(x, y, width, height);
}

/// Files' navigation pane is shown when the window is wide enough.
fn files_sidebar_width(width: usize) -> usize {
    if width >= 620 { 196 } else { 0 }
}

/// The folders in the root directory, for the navigation pane (at most 4).
fn files_root_folders(disk: Option<RootInfo>) -> ([FileEntry; 4], usize) {
    let blank = FileEntry { name: [b' '; 11], attributes: 0, first_cluster: 0, size: 0 };
    let mut found = [blank; 4];
    let mut count = 0usize;
    if let Some(root) = disk {
        let mut index = 0usize;
        while count < 4 {
            let Some(file) = file_at_directory(root, 0, index) else { break };
            if file.attributes & 0x10 != 0 && file.first_cluster >= 2 { found[count] = file; count += 1; }
            index += 1;
        }
    }
    (found, count)
}

/// Files' navigation pane: Home, the folders in it, and This PC with the AOS drive's space.
fn draw_files_sidebar(info: &BootInfo, x: usize, y: usize, side: usize, height: usize,
                      radius: usize, disk: Option<RootInfo>, at_home: bool) {
    const TINT: [u8; 3] = [238, 243, 251];
    rounded_rect(info, x + 2, y + 50, side, height - 52, radius, TINT, 255);
    fill_rect(info, x + 2, y + 50, side, 24, TINT);
    fill_rect(info, x + side - 14, y + 50, 16, height - 52, TINT);
    fill_rect(info, x + 2 + side, y + 50, 1, height - 52, [220, 228, 242]);
    rounded_rect(info, x + 12, y + 62, side - 20, 30, 10,
                 if at_home { [216, 230, 252] } else { TINT }, 255);
    rounded_rect(info, x + 24, y + 70, 9, 5, 2, [78, 152, 245], 255);
    rounded_rect(info, x + 24, y + 73, 18, 12, 3, [64, 140, 240], 255);
    draw_text(info, x + 52, y + 69, "Home", 1, HEALTH_TEXT);
    // The folders in Home, one level in.
    let (folders, folder_count) = files_root_folders(disk);
    let top_of_path = if FILES_DEPTH.load(Ordering::Relaxed) > 0 {
        Some(unsafe { (*core::ptr::addr_of!(FILES_PATH))[0] })
    } else { None };
    for (row, folder) in folders[..folder_count].iter().enumerate() {
        let fy = y + 94 + row * 28;
        if top_of_path == Some(folder.name) {
            rounded_rect(info, x + 12, fy, side - 20, 26, 10, [216, 230, 252], 255);
        }
        rounded_rect(info, x + 34, fy + 8, 8, 4, 2, [120, 170, 246], 255);
        rounded_rect(info, x + 34, fy + 10, 16, 10, 3, [96, 156, 244], 255);
        let mut name = TextBuf::new();
        short_name(&folder.name, &mut name);
        draw_text_fit(info, x + 58, fy + 5, name.as_str(), 1, HEALTH_TEXT, side.saturating_sub(70));
    }
    let y = y + folder_count * 28;
    draw_text(info, x + 22, y + 110, "This PC", 1, HEALTH_MUTED);
    // The drive: a disk body with a light.
    rounded_rect(info, x + 22, y + 136, 26, 16, 4, [112, 128, 160], 255);
    fill_rect(info, x + 26, y + 145, 18, 2, [196, 210, 234]);
    circle(info, x + 43, y + 140, 2, [96, 220, 140], 255);
    let live = USE_RAM_DISK.load(Ordering::Relaxed);
    draw_text(info, x + 56, y + 135, if live { "AOS Live (RAM)" } else { "AOS (C:)" },
              1, HEALTH_TEXT);
    let bar_w = side.saturating_sub(40);
    match disk.and_then(volume_space).filter(|&(total, _)| total > 0) {
        Some((total, free)) => {
            let used = (total - free) * 1000 / total;
            draw_meter(info, x + 22, y + 162, bar_w, used,
                       if free * 10 < total { [224, 72, 92] } else { HEALTH_BAR });
            let mut first = TextBuf::new();
            first.size(free).push(b" free");
            let mut second = TextBuf::new();
            second.push(b"of ").size(total);
            draw_text(info, x + 22, y + 176, first.as_str(), 1, HEALTH_MUTED);
            draw_text(info, x + 22, y + 194, second.as_str(), 1, HEALTH_MUTED);
        }
        None => draw_text(info, x + 22, y + 166, "Not available", 1, HEALTH_MUTED),
    }
}
