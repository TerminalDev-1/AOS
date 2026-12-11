//! ADisk, the disk app: the computer's disk, its partitions and the
//! unallocated space between them, with a bar that shows how the disk is
//! divided and the used and free space of the AOS data volume. It reads the
//! disk's partition table directly (this view never writes).

use super::*;

const INK: [u8; 3] = [33, 50, 86];
const MUTED: [u8; 3] = [100, 118, 150];
const SYSTEM: [u8; 3] = [64, 138, 240];
const DATA: [u8; 3] = [132, 115, 226];
const OTHER: [u8; 3] = [38, 166, 98];
const FREE: [u8; 3] = [196, 205, 222];
const SECTOR: u64 = 512;
/// Gaps under 1 MiB are partition alignment, not space you can use.
const MIN_GAP: u64 = 2048;

#[derive(Clone, Copy)]
struct Part { kind: u8, start: u64, sectors: u64 }

fn kind_name(kind: u8) -> &'static str {
    match kind {
        0xef => "EFI system",
        0x01 => "AOS data",
        0x04 | 0x06 | 0x0e => "FAT16",
        0x0b | 0x0c => "FAT32",
        0x07 => "NTFS / exFAT",
        0x83 => "Linux",
        0x82 => "Linux swap",
        _ => "Other",
    }
}

fn colour(kind: u8) -> [u8; 3] {
    match kind { 0xef => SYSTEM, 0x01 => DATA, _ => OTHER }
}

/// The file system named in a partition's first sector, if any.
fn file_system(part: Part) -> &'static str {
    let mut boot = [0u8; 512];
    if !ata_read_sector_raw(part.start as u32, &mut boot) { return "Unknown"; }
    if &boot[3..7] == b"NTFS" { return "NTFS"; }
    if &boot[3..11] == b"EXFAT   " { return "exFAT"; }
    if &boot[82..87] == b"FAT32" { return "FAT32"; }
    if &boot[54..59] == b"FAT16" { return "FAT16"; }
    if &boot[54..59] == b"FAT12" { return "FAT12"; }
    "Unknown"
}

struct Row { name: TextBuf, system: TextBuf, size: TextBuf, usage: TextBuf, colour: [u8; 3],
             gap: bool, start: u64, sectors: u64 }

/// Draws the app into the window.
pub(crate) fn render(info: &BootInfo) {
    let (x, y, width, height) = window_rect(info);
    let radius = if WINDOW_MAXIMIZED.load(Ordering::Relaxed) { 0 } else { 16 };
    rounded_rect(info, x + 2, y + 50, width - 4, height - 52, radius, [244, 247, 253], 255);
    fill_rect(info, x + 2, y + 50, width - 4, 24, [244, 247, 253]);

    let total = ata_identify_sectors().unwrap_or(0) as u64;
    let inner_x = x + 24;
    let inner_w = width.saturating_sub(48);
    let mut mbr = [0u8; 512];
    let readable = total > 0 && ata_read_sector_raw(0, &mut mbr);
    if !readable {
        draw_text(info, inner_x, y + 74, "No disk found", 2, INK);
        draw_text(info, inner_x, y + 110, "ADisk could not read a disk in this computer.", 1, MUTED);
        mark_dirty(x, y, width, height);
        return;
    }

    // Partitions from the table, sorted by position.
    let mut parts = [Part { kind: 0, start: 0, sectors: 0 }; 4];
    let mut count = 0;
    if mbr[510] == 0x55 && mbr[511] == 0xaa {
        for slot in 0..4 {
            let entry = &mbr[446 + slot * 16..462 + slot * 16];
            let start = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as u64;
            let sectors = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as u64;
            if entry[4] != 0 && sectors > 0 && start < total {
                parts[count] = Part { kind: entry[4], start, sectors: sectors.min(total - start) };
                count += 1;
            }
        }
    }
    parts[..count].sort_unstable_by_key(|part| part.start);

    // The data volume's used and free space, from its file system.
    let data_space = read_disk_info().and_then(volume_space);

    let mut rows: [Option<Row>; 9] = [const { None }; 9];
    let mut used_rows = 0;
    let mut allocated = 0u64;
    let mut cursor = 2048u64;
    let push_gap = |rows: &mut [Option<Row>; 9], used_rows: &mut usize, from: u64, to: u64| {
        if to > from + MIN_GAP && *used_rows < rows.len() {
            let mut row = Row { name: TextBuf::new(), system: TextBuf::new(), size: TextBuf::new(),
                                usage: TextBuf::new(), colour: FREE, gap: true,
                                start: from, sectors: to - from };
            row.name.push(b"Unallocated");
            row.size.size((to - from) * SECTOR);
            row.usage.push(b"Free to use");
            rows[*used_rows] = Some(row);
            *used_rows += 1;
        }
    };
    for (index, part) in parts[..count].iter().enumerate() {
        push_gap(&mut rows, &mut used_rows, cursor, part.start);
        let mut row = Row { name: TextBuf::new(), system: TextBuf::new(), size: TextBuf::new(),
                            usage: TextBuf::new(), colour: colour(part.kind), gap: false,
                            start: part.start, sectors: part.sectors };
        row.name.push(b"Partition ").num(index as u64 + 1).push(b"  ").push(kind_name(part.kind).as_bytes());
        row.system.push(file_system(*part).as_bytes());
        row.size.size(part.sectors * SECTOR);
        match (part.kind, data_space) {
            (0x01, Some((size, free))) if size > 0 => {
                row.usage.size(size - free).push(b" used, ").size(free).push(b" free");
            }
            _ => { row.usage.push(b"-"); }
        }
        allocated += part.sectors;
        cursor = cursor.max(part.start + part.sectors);
        if used_rows < rows.len() { rows[used_rows] = Some(row); used_rows += 1; }
    }
    push_gap(&mut rows, &mut used_rows, cursor, total);
    let unallocated = total.saturating_sub(allocated + 2048).min(total);
    // Under 1 MiB is only partition alignment.
    let unallocated = if unallocated < MIN_GAP { 0 } else { unallocated };

    // Header: the disk.
    let mut model = [0u8; 40];
    let model_len = disk_model(&mut model);
    let mut title = TextBuf::new();
    title.push(b"Disk 0");
    if model_len > 0 {
        title.push(b"   ").push(&model[..model_len]);
    }
    draw_text_fit(info, inner_x, y + 62, title.as_str(), 2, INK, inner_w);
    let mut summary = TextBuf::new();
    summary.size(total * SECTOR).push(if ahci::active() { b"  SATA disk   |   " } else { b"  IDE disk   |   " })
           .num(count as u64).push(if count == 1 { b" partition   |   " } else { b" partitions   |   " })
           .size(unallocated * SECTOR).push(b" unallocated");
    draw_text_fit(info, inner_x, y + 92, summary.as_str(), 1, MUTED, inner_w);

    // The layout bar: every partition and gap, in proportion to its size.
    let bar_y = y + 120;
    rounded_rect(info, inner_x, bar_y, inner_w, 26, 8, FREE, 255);
    // The first MiB (partition table and alignment) is not part of the bar.
    let span = total.saturating_sub(2048).max(1);
    for row in rows[..used_rows].iter().flatten().filter(|row| !row.gap) {
        let from = inner_w as u64 * row.start.saturating_sub(2048) / span;
        let to = inner_w as u64 * (row.start + row.sectors).saturating_sub(2048) / span;
        let w = (to - from).max(2) as usize;
        rounded_rect(info, inner_x + from as usize, bar_y, w.min(inner_w - from as usize), 26, 6,
                     row.colour, 255);
    }

    // The table.
    let table_y = bar_y + 44;
    let columns = [inner_x + 18, inner_x + inner_w * 40 / 100, inner_x + inner_w * 55 / 100,
                   inner_x + inner_w * 70 / 100];
    for (column, label) in columns.into_iter().zip(["Volume", "File system", "Size", "Used / free"]) {
        draw_text(info, column, table_y, label, 1, MUTED);
    }
    fill_rect(info, inner_x, table_y + 18, inner_w, 1, [221, 229, 241]);
    let room = (y + height).saturating_sub(table_y + 28 + 12) / 32;
    for (index, row) in rows[..used_rows].iter().flatten().enumerate().take(room) {
        let ry = table_y + 26 + index * 32;
        if index % 2 == 0 { rounded_rect(info, inner_x, ry - 4, inner_w, 30, 8, [250, 252, 255], 255); }
        rounded_rect(info, inner_x + 4, ry + 4, 8, 12, 3, row.colour, 255);
        draw_text_fit(info, columns[0], ry + 2, row.name.as_str(), 1, INK, columns[1] - columns[0] - 8);
        draw_text_fit(info, columns[1], ry + 2, row.system.as_str(), 1, MUTED, columns[2] - columns[1] - 8);
        draw_text_fit(info, columns[2], ry + 2, row.size.as_str(), 1, INK, columns[3] - columns[2] - 8);
        draw_text_fit(info, columns[3], ry + 2, row.usage.as_str(), 1, MUTED,
                      inner_x + inner_w - columns[3] - 8);
    }
    if count == 0 {
        draw_text(info, inner_x + 18, table_y + 58, "This disk has no partitions.", 1, MUTED);
    }
    serial_write(b"AOS ADisk shown\r\n");
    mark_dirty(x, y, width, height);
}
