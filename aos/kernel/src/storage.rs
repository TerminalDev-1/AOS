//! Disk sector access (AHCI when the PC has it, legacy IDE otherwise) and the
//! FAT12, FAT16 and FAT32 volumes used for files.

use super::*;
use core::sync::atomic::{AtomicBool as SpaceFlag, AtomicU8, AtomicU32};

static DISK_MODEL: [AtomicU8; 40] = [const { AtomicU8::new(0) }; 40];

/// Keeps the drive's model name from its IDENTIFY data (words 27-46, two
/// ASCII characters per word, high byte first).
pub(crate) fn remember_disk_model(word: &dyn Fn(usize) -> u16) {
    for index in 0..20 {
        let value = word(27 + index);
        DISK_MODEL[2 * index].store((value >> 8) as u8, Ordering::Relaxed);
        DISK_MODEL[2 * index + 1].store(value as u8, Ordering::Relaxed);
    }
}

/// The drive's model name, trimmed; empty until the drive was identified.
pub(crate) fn disk_model(out: &mut [u8; 40]) -> usize {
    for (index, byte) in out.iter_mut().enumerate() {
        let value = DISK_MODEL[index].load(Ordering::Relaxed);
        *byte = if (0x20..0x7f).contains(&value) { value } else { b' ' };
    }
    let start = out.iter().position(|&b| b != b' ').unwrap_or(40);
    out.copy_within(start.., 0);
    let mut length = 40 - start;
    while length > 0 && out[length - 1] == b' ' { length -= 1; }
    length
}

static SPACE_VALID: SpaceFlag = SpaceFlag::new(false);
static SPACE_KEY: AtomicU64 = AtomicU64::new(0);
static SPACE_TOTAL: AtomicU64 = AtomicU64::new(0);
static SPACE_FREE: AtomicU64 = AtomicU64::new(0);

/// The volume's size and free space, in bytes. Counting free clusters reads
/// the whole FAT, so the answer is kept until the FAT next changes.
pub(crate) fn volume_space(root: RootInfo) -> Option<(u64, u64)> {
    if root.sectors_per_cluster == 0 || root.volume_end_lba <= root.data_lba { return None; }
    let key = (root.fat_lba as u64) << 32 | root.volume_end_lba as u64;
    let cacheable = root.source == SOURCE_RUNNING;
    if cacheable && SPACE_VALID.load(Ordering::Relaxed) && SPACE_KEY.load(Ordering::Relaxed) == key {
        return Some((SPACE_TOTAL.load(Ordering::Relaxed), SPACE_FREE.load(Ordering::Relaxed)));
    }
    let clusters = (root.volume_end_lba - root.data_lba) / root.sectors_per_cluster;
    let mut free = 0u64;
    if root.fat32 && fsinfo_free(root).is_some() {
        // FAT32 keeps its free-cluster count in the FSInfo sector.
        let count = fsinfo_free(root).unwrap_or(0).min(clusters) as u64;
        let cluster_bytes = root.sectors_per_cluster as u64 * 512;
        return Some((clusters as u64 * cluster_bytes, count * cluster_bytes));
    }
    if root.fat16 || root.fat32 {
        let size = if root.fat32 { 4usize } else { 2 };
        let mut cluster = 0u32;
        'sectors: for sector in 0..root.fat_size {
            let mut data = [0u8; 512];
            if !sector_read(root, root.fat_lba + sector, &mut data) { return None; }
            for slot in 0..512 / size {
                if cluster >= clusters + 2 { break 'sectors; }
                let at = slot * size;
                let used = data[at] != 0 || data[at + 1] != 0
                    || (root.fat32 && (data[at + 2] != 0 || data[at + 3] & 0x0f != 0));
                if cluster >= 2 && !used { free += 1; }
                cluster += 1;
            }
        }
    } else {
        let fat_sectors = root.fat_size.min(12) as usize;
        let mut fat = [0u8; 12 * 512];
        for sector in 0..fat_sectors {
            let mut data = [0u8; 512];
            if !sector_read(root, root.fat_lba + sector as u32, &mut data) { return None; }
            fat[sector * 512..sector * 512 + 512].copy_from_slice(&data);
        }
        let entries = (fat_sectors * 512 * 2 / 3) as u32;
        for cluster in 2..(clusters + 2).min(entries) {
            let at = (cluster * 3 / 2) as usize;
            let pair = u16::from_le_bytes([fat[at], fat[at + 1]]);
            let value = if cluster & 1 == 0 { pair & 0x0fff } else { pair >> 4 };
            if value == 0 { free += 1; }
        }
    }
    let cluster_bytes = root.sectors_per_cluster as u64 * 512;
    let space = (clusters as u64 * cluster_bytes, free * cluster_bytes);
    if cacheable {
        SPACE_TOTAL.store(space.0, Ordering::Relaxed);
        SPACE_FREE.store(space.1, Ordering::Relaxed);
        SPACE_KEY.store(key, Ordering::Relaxed);
        SPACE_VALID.store(true, Ordering::Relaxed);
    }
    Some(space)
}

#[derive(Clone, Copy)]
pub(crate) struct RootInfo {
    pub(crate) fat_lba: u32,
    pub(crate) fat_size: u32,
    pub(crate) fat_count: u32,
    pub(crate) lba: u32,
    pub(crate) sectors: u32,
    pub(crate) data_lba: u32,
    pub(crate) volume_end_lba: u32,
    pub(crate) sectors_per_cluster: u32,
    pub(crate) entries: usize,
    /// Where sectors come from: the running volume, the raw disk (Setup
    /// writing the new volume) or the pristine seed image (Setup's copy source).
    pub(crate) source: u8,
    /// FAT16 (16-bit entries) rather than FAT12.
    pub(crate) fat16: bool,
    /// FAT32 (32-bit entries, root directory in clusters).
    pub(crate) fat32: bool,
    /// FAT32: the first cluster of the root directory.
    pub(crate) root_cluster: u32,
    /// FAT32: the FSInfo sector (free-cluster count).
    pub(crate) info_lba: u32,
}

pub(crate) const SOURCE_RUNNING: u8 = 0;
pub(crate) const SOURCE_DISK: u8 = 1;
pub(crate) const SOURCE_SEED: u8 = 2;

impl RootInfo {
    /// The first cluster value that marks the end of a chain.
    fn chain_end(self) -> u32 {
        if self.fat32 { 0x0fff_fff8 } else if self.fat16 { 0xfff8 } else { 0xff8 }
    }
    /// The value written to end a chain.
    fn eoc(self) -> u32 {
        if self.fat32 { 0x0fff_ffff } else if self.fat16 { 0xffff } else { 0x0fff }
    }
}

static SEED_PTR: AtomicUsize = AtomicUsize::new(0);
static SEED_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Tells the file layer where the pristine seed image is (for Setup).
pub(crate) fn set_seed(pointer: usize, size: usize) {
    SEED_PTR.store(pointer, Ordering::Relaxed);
    SEED_SIZE.store(size, Ordering::Relaxed);
}

fn seed_read(lba: u32, buffer: &mut [u8; 512]) -> bool {
    let offset = lba as usize * 512;
    let pointer = SEED_PTR.load(Ordering::Relaxed);
    if pointer == 0 || offset + 512 > SEED_SIZE.load(Ordering::Relaxed) { return false; }
    unsafe { core::ptr::copy_nonoverlapping((pointer + offset) as *const u8,
                                            buffer.as_mut_ptr(), 512); }
    true
}

fn sector_read(root: RootInfo, lba: u32, buffer: &mut [u8; 512]) -> bool {
    match root.source {
        SOURCE_DISK => ata_read_sector_raw(lba, buffer),
        SOURCE_SEED => seed_read(lba, buffer),
        _ => ata_read_sector(lba, buffer),
    }
}

fn sector_write(root: RootInfo, lba: u32, buffer: &[u8; 512]) -> bool {
    match root.source {
        SOURCE_DISK => ata_write_sector_raw(lba, buffer),
        SOURCE_SEED => false,
        _ => ata_write_sector(lba, buffer),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FileEntry {
    pub(crate) name: [u8; 11],
    pub(crate) attributes: u8,
    pub(crate) first_cluster: u32,
    pub(crate) size: u32,
}

pub(crate) fn inw(port: u16) -> u16 {
    let value: u16;
    unsafe { asm!("in ax, dx", in("dx") port, out("ax") value) }
    value
}

pub(crate) fn outw(port: u16, value: u16) {
    unsafe { asm!("out dx, ax", in("dx") port, in("ax") value) }
}

pub(crate) fn ata_read_sector(lba: u32, buffer: &mut [u8; 512]) -> bool {
    if USE_RAM_DISK.load(Ordering::Relaxed) {
        let offset = lba as usize * 512;
        let pointer = RAM_DISK_PTR.load(Ordering::Relaxed);
        if pointer == 0 || offset + 512 > RAM_DISK_SIZE.load(Ordering::Relaxed) {
            return false;
        }
        unsafe { core::ptr::copy_nonoverlapping((pointer + offset) as *const u8,
                                                buffer.as_mut_ptr(), 512); }
        return true;
    }
    ata_read_sector_raw(lba, buffer)
}

/// One sector from the disk itself (never the RAM disk): the SATA disk on an
/// AHCI controller when there is one, otherwise the legacy IDE disk.
pub(crate) fn ata_read_sector_raw(lba: u32, buffer: &mut [u8; 512]) -> bool {
    if ahci::active() { ahci::read_sector(lba, buffer) } else { ide_read_sector(lba, buffer) }
}

static DISK_LOCKED: AtomicBool = AtomicBool::new(false);
static SETUP_WRITING: AtomicBool = AtomicBool::new(false);

/// Started from installation media: from now on the internal disk can only be
/// written by Setup (see `set_setup_writing`).
pub(crate) fn lock_disk_writes() {
    DISK_LOCKED.store(true, Ordering::Relaxed);
}

/// Setup turns this on for the duration of an install.
pub(crate) fn set_setup_writing(on: bool) {
    SETUP_WRITING.store(on, Ordering::Relaxed);
}

pub(crate) fn ata_write_sector_raw(lba: u32, buffer: &[u8; 512]) -> bool {
    if DISK_LOCKED.load(Ordering::Relaxed) && !SETUP_WRITING.load(Ordering::Relaxed) {
        return false;
    }
    if ahci::active() { ahci::write_sector(lba, buffer) } else { ide_write_sector(lba, buffer) }
}

pub(crate) fn ata_identify_sectors() -> Option<u32> {
    if ahci::active() { ahci::sectors() } else { ide_identify_sectors() }
}

fn ide_read_sector(lba: u32, buffer: &mut [u8; 512]) -> bool {
    if lba > 0x0fff_ffff {
        return false;
    }
    outb(0x1f6, 0xe0 | ((lba >> 24) as u8 & 0x0f));
    outb(0x1f2, 1);
    outb(0x1f3, lba as u8);
    outb(0x1f4, (lba >> 8) as u8);
    outb(0x1f5, (lba >> 16) as u8);
    outb(0x1f7, 0x20);
    let mut ready = false;
    for _ in 0..1_000_000 {
        let status = inb(0x1f7);
        if status & 0x21 != 0 {
            return false;
        }
        if status & 0x88 == 0x08 {
            ready = true;
            break;
        }
    }
    if !ready {
        return false;
    }
    for i in 0..256 {
        let word = inw(0x1f0);
        buffer[2 * i] = word as u8;
        buffer[2 * i + 1] = (word >> 8) as u8;
    }
    true
}

pub(crate) fn ata_write_sector(lba: u32, buffer: &[u8; 512]) -> bool {
    if USE_RAM_DISK.load(Ordering::Relaxed) {
        let offset = lba as usize * 512;
        let pointer = RAM_DISK_PTR.load(Ordering::Relaxed);
        if pointer == 0 || offset + 512 > RAM_DISK_SIZE.load(Ordering::Relaxed) {
            return false;
        }
        unsafe { core::ptr::copy_nonoverlapping(buffer.as_ptr(),
                                                (pointer + offset) as *mut u8, 512); }
        return true;
    }
    ata_write_sector_raw(lba, buffer)
}

fn ide_write_sector(lba: u32, buffer: &[u8; 512]) -> bool {
    if lba > 0x0fff_ffff { return false; }
    outb(0x1f6, 0xe0 | ((lba >> 24) as u8 & 0x0f));
    outb(0x1f2, 1);
    outb(0x1f3, lba as u8);
    outb(0x1f4, (lba >> 8) as u8);
    outb(0x1f5, (lba >> 16) as u8);
    outb(0x1f7, 0x30);
    let mut ready = false;
    for _ in 0..1_000_000 {
        let status = inb(0x1f7);
        if status & 0x21 != 0 { return false; }
        if status & 0x88 == 0x08 { ready = true; break; }
    }
    if !ready { return false; }
    for i in 0..256 {
        outw(0x1f0, u16::from_le_bytes([buffer[2 * i], buffer[2 * i + 1]]));
    }
    outb(0x1f7, 0xe7);                 // flush ATA write cache
    for _ in 0..1_000_000 {
        let status = inb(0x1f7);
        if status & 0x80 == 0 { return status & 0x21 == 0; }
    }
    false
}

pub(crate) fn read_root_info() -> Option<RootInfo> {
    parse_volume(&|lba, buffer| ata_read_sector(lba, buffer), SOURCE_RUNNING)
}

/// The AOS data volume on the disk itself, read without mounting it.
pub(crate) fn read_disk_info() -> Option<RootInfo> {
    parse_volume(&|lba, buffer| ata_read_sector_raw(lba, buffer), SOURCE_DISK)
}

/// The pristine seed image (after `set_seed`), which Setup copies from.
pub(crate) fn read_seed_info() -> Option<RootInfo> {
    parse_volume(&|lba, buffer| seed_read(lba, buffer), SOURCE_SEED)
}

fn parse_volume(read: &dyn Fn(u32, &mut [u8; 512]) -> bool, source: u8) -> Option<RootInfo> {
    let mut boot = [0u8; 512];
    if !read(0, &mut boot) || boot[510] != 0x55 || boot[511] != 0xaa {
        return None;
    }
    let mut volume_lba = 0u32;
    if u16::from_le_bytes([boot[11], boot[12]]) != 512 {
        for slot in 0..4 {
            let at = 446 + slot * 16;
            if boot[at + 4] == 0x01 {
                volume_lba = u32::from_le_bytes(
                    [boot[at + 8], boot[at + 9], boot[at + 10], boot[at + 11]]);
                break;
            }
        }
        if volume_lba == 0 || !read(volume_lba, &mut boot) { return None; }
    }
    let sector_size = u16::from_le_bytes([boot[11], boot[12]]);
    if sector_size != 512 || boot[16] == 0 {
        return None;
    }
    let fat32 = &boot[82..90] == b"FAT32   ";
    let reserved = u16::from_le_bytes([boot[14], boot[15]]) as u32;
    let fat_size = if fat32 { u32::from_le_bytes([boot[36], boot[37], boot[38], boot[39]]) }
        else { u16::from_le_bytes([boot[22], boot[23]]) as u32 };
    let entries = u16::from_le_bytes([boot[17], boot[18]]) as u32;
    let root_lba = volume_lba + reserved + boot[16] as u32 * fat_size;
    let root_sectors = (entries * 32).div_ceil(512);
    let total16 = u16::from_le_bytes([boot[19], boot[20]]) as u32;
    let total_sectors = if total16 != 0 { total16 }
        else { u32::from_le_bytes([boot[32], boot[33], boot[34], boot[35]]) };
    let mut root = RootInfo {
        fat_lba: volume_lba + reserved,
        fat_size,
        fat_count: boot[16] as u32,
        lba: root_lba,
        sectors: root_sectors,
        data_lba: root_lba + root_sectors,
        volume_end_lba: volume_lba + total_sectors,
        sectors_per_cluster: boot[13] as u32,
        entries: 0,
        source,
        fat16: &boot[54..62] == b"FAT16   ",
        fat32,
        root_cluster: if fat32 { u32::from_le_bytes([boot[44], boot[45], boot[46], boot[47]]) } else { 0 },
        info_lba: if fat32 { volume_lba + u16::from_le_bytes([boot[48], boot[49]]) as u32 } else { 0 },
    };
    // Count the root directory's entries in one pass.
    let mut count = 0usize;
    walk_directory(root, 0, &mut |lba| {
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { return false; }
        for slot in 0..16 {
            let entry = &data[slot * 32..slot * 32 + 32];
            if entry[0] == 0 { return false; }
            if entry[0] != 0xe5 && entry[11] != 0x0f && entry[11] & 0x08 == 0 { count += 1; }
        }
        true
    });
    root.entries = count;
    Some(root)
}

/// Calls `visit` with the LBA of each sector of a directory (0 is the root)
/// until it returns false or the directory ends.
fn walk_directory(root: RootInfo, directory: u32, visit: &mut dyn FnMut(u32) -> bool) {
    if directory == 0 && !root.fat32 {
        for sector in 0..root.sectors {
            if !visit(root.lba + sector) { return; }
        }
        return;
    }
    let spc = root.sectors_per_cluster.max(1);
    let limit = (root.volume_end_lba - root.data_lba) / spc;
    let mut cluster = if directory == 0 { root.root_cluster } else { directory };
    for _ in 0..limit {
        if !(2..root.chain_end()).contains(&cluster) { return; }
        for sector in 0..spc {
            if !visit(root.data_lba + (cluster - 2) * spc + sector) { return; }
        }
        match fat_next(root, cluster) { Some(next) => cluster = next, None => return }
    }
}

/// A directory entry's first cluster (the high half is only used by FAT32).
fn entry_cluster(root: RootInfo, entry: &[u8]) -> u32 {
    let low = u16::from_le_bytes([entry[26], entry[27]]) as u32;
    if root.fat32 { (u16::from_le_bytes([entry[20], entry[21]]) as u32) << 16 | low } else { low }
}

fn set_entry_cluster(root: RootInfo, entry: &mut [u8], cluster: u32) {
    entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
    if root.fat32 { entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes()); }
}

pub(crate) fn file_at(root: RootInfo, wanted: usize) -> Option<FileEntry> {
    file_at_directory(root, 0, wanted)
}

pub(crate) fn file_at_directory(root: RootInfo, directory: u32, wanted: usize) -> Option<FileEntry> {
    let mut index = 0usize;
    let mut found = None;
    walk_directory(root, directory, &mut |lba| {
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { return false; }
        for slot in 0..16 {
            let entry = &data[slot * 32..slot * 32 + 32];
            if entry[0] == 0 { return false; }
            if entry[0] == 0xe5 || entry[11] == 0x0f || entry[11] & 0x08 != 0
                || (directory != 0 && entry[0] == b'.') { continue; }
            if index == wanted {
                let mut name = [0u8; 11];
                name.copy_from_slice(&entry[..11]);
                found = Some(FileEntry {
                    name,
                    attributes: entry[11],
                    first_cluster: entry_cluster(root, entry),
                    size: u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]),
                });
                return false;
            }
            index += 1;
        }
        true
    });
    found
}

pub(crate) fn directory_count(root: RootInfo, directory: u32) -> usize {
    let mut count = 0usize;
    walk_directory(root, directory, &mut |lba| {
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { return false; }
        for slot in 0..16 {
            let entry = &data[slot * 32..slot * 32 + 32];
            if entry[0] == 0 { return false; }
            if entry[0] == 0xe5 || entry[11] == 0x0f || entry[11] & 0x08 != 0
                || (directory != 0 && entry[0] == b'.') { continue; }
            count += 1;
        }
        true
    });
    count
}

/// Finds a file or folder by its 8.3 name inside a directory (0 = the root).
pub(crate) fn find_in(root: RootInfo, directory: u32, name: &[u8; 11]) -> Option<FileEntry> {
    let mut index = 0usize;
    while let Some(file) = file_at_directory(root, directory, index) {
        if &file.name == name { return Some(file); }
        index += 1;
    }
    None
}

pub(crate) fn find_file(root: RootInfo, name: &[u8; 11]) -> Option<FileEntry> {
    let mut index = 0usize;
    while let Some(file) = file_at_directory(root, 0, index) {
        if &file.name == name { return Some(file); }
        index += 1;
    }
    None
}

pub(crate) fn fat_next(root: RootInfo, cluster: u32) -> Option<u32> {
    if root.fat32 {
        let offset = cluster * 4;
        let mut data = [0u8; 512];
        if !sector_read(root, root.fat_lba + offset / 512, &mut data) { return None; }
        let at = (offset % 512) as usize;
        return Some(u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) & 0x0fff_ffff);
    }
    if root.fat16 {
        let offset = cluster * 2;
        let mut data = [0u8; 512];
        if !sector_read(root, root.fat_lba + offset / 512, &mut data) { return None; }
        let at = (offset % 512) as usize;
        return Some(u16::from_le_bytes([data[at], data[at + 1]]) as u32);
    }
    let offset = cluster * 3 / 2;
    let mut data = [0u8; 512];
    if !sector_read(root, root.fat_lba + offset / 512, &mut data) { return None; }
    let pos = (offset % 512) as usize;
    let low = data[pos];
    let high = if pos == 511 {
        if !sector_read(root, root.fat_lba + offset / 512 + 1, &mut data) { return None; }
        data[0]
    } else { data[pos + 1] };
    let pair = u16::from_le_bytes([low, high]);
    Some((if cluster & 1 == 0 { pair & 0x0fff } else { pair >> 4 }) as u32)
}

pub(crate) fn read_file(root: RootInfo, file: FileEntry, output: &mut [u8]) -> usize {
    let mut cluster = file.first_cluster;
    let mut total = 0usize;
    let limit = (file.size as usize).min(output.len());
    while total < limit && (2..root.chain_end()).contains(&cluster) {
        for sector in 0..root.sectors_per_cluster {
            if total >= limit { break; }
            let mut data = [0u8; 512];
            let lba = root.data_lba + (cluster - 2) * root.sectors_per_cluster + sector;
            if !sector_read(root, lba, &mut data) { return total; }
            let n = (limit - total).min(512);
            output[total..total + n].copy_from_slice(&data[..n]);
            total += n;
        }
        cluster = match fat_next(root, cluster) { Some(next) => next, None => break };
    }
    total
}

pub(crate) fn fat_set(root: RootInfo, cluster: u32, value: u32) -> bool {
    SPACE_VALID.store(false, Ordering::Relaxed);
    if root.fat32 {
        let offset = cluster * 4;
        let at = (offset % 512) as usize;
        for copy in 0..root.fat_count {
            let lba = root.fat_lba + copy * root.fat_size + offset / 512;
            let mut data = [0u8; 512];
            if !sector_read(root, lba, &mut data) { return false; }
            // The top four bits of a FAT32 entry are reserved: keep them.
            let old = u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
            let merged = (old & 0xf000_0000) | (value & 0x0fff_ffff);
            data[at..at + 4].copy_from_slice(&merged.to_le_bytes());
            if !sector_write(root, lba, &data) { return false; }
        }
        return true;
    }
    if root.fat16 {
        let offset = cluster * 2;
        let at = (offset % 512) as usize;
        for copy in 0..root.fat_count {
            let lba = root.fat_lba + copy * root.fat_size + offset / 512;
            let mut data = [0u8; 512];
            if !sector_read(root, lba, &mut data) { return false; }
            data[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
            if !sector_write(root, lba, &data) { return false; }
        }
        return true;
    }
    let value = value as u16;
    let offset = cluster * 3 / 2;
    let sector = offset / 512;
    let pos = (offset % 512) as usize;
    for copy in 0..root.fat_count {
        let lba = root.fat_lba + copy * root.fat_size + sector;
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { return false; }
        let mut next = [0u8; 512];
        if pos == 511 && !sector_read(root, lba + 1, &mut next) { return false; }
        let high = if pos == 511 { next[0] } else { data[pos + 1] };
        if cluster & 1 == 0 {
            data[pos] = value as u8;
            let updated = (high & 0xf0) | ((value >> 8) as u8 & 0x0f);
            if pos == 511 { next[0] = updated; } else { data[pos + 1] = updated; }
        } else {
            data[pos] = (data[pos] & 0x0f) | ((value << 4) as u8 & 0xf0);
            if pos == 511 { next[0] = (value >> 4) as u8; }
            else { data[pos + 1] = (value >> 4) as u8; }
        }
        if !sector_write(root, lba, &data) { return false; }
        if pos == 511 && !sector_write(root, lba + 1, &next) { return false; }
    }
    true
}

pub(crate) fn save_text(root: RootInfo, name: &[u8; 11], content: &[u8]) -> bool {
    content.len() <= 4096 && save_file(root, name, content)
}

/// FAT32's free-cluster count, kept in the FSInfo sector so it never has to
/// read the whole FAT (u32::MAX when unknown).
fn fsinfo_free(root: RootInfo) -> Option<u32> {
    if !root.fat32 { return None; }
    let mut data = [0u8; 512];
    if !sector_read(root, root.info_lba, &mut data) { return None; }
    if &data[..4] != b"RRaA" || &data[484..488] != b"rrAa" { return None; }
    let free = u32::from_le_bytes([data[488], data[489], data[490], data[491]]);
    (free != u32::MAX).then_some(free)
}

/// Adds `change` to FAT32's free-cluster count in FSInfo.
fn fsinfo_adjust(root: RootInfo, change: i64, next_free: u32) {
    if !root.fat32 { return; }
    let mut data = [0u8; 512];
    if !sector_read(root, root.info_lba, &mut data) || &data[..4] != b"RRaA" { return; }
    let free = u32::from_le_bytes([data[488], data[489], data[490], data[491]]);
    if free == u32::MAX { return; }
    let updated = (free as i64 + change).clamp(0, u32::MAX as i64 - 1) as u32;
    data[488..492].copy_from_slice(&updated.to_le_bytes());
    data[492..496].copy_from_slice(&next_free.to_le_bytes());
    sector_write(root, root.info_lba, &data);
}

/// Frees a cluster chain.
fn release_chain(root: RootInfo, start: u32) {
    let clusters = (root.volume_end_lba - root.data_lba) / root.sectors_per_cluster.max(1);
    let mut current = start;
    let mut freed = 0i64;
    for _ in 0..clusters {
        if !(2..root.chain_end()).contains(&current) { break; }
        let next = fat_next(root, current).unwrap_or(root.eoc());
        if !fat_set(root, current, 0) { break; }
        freed += 1;
        current = next;
    }
    if freed > 0 {
        ALLOC_HINT.store(2, Ordering::Relaxed);
        fsinfo_adjust(root, freed, 2);
    }
}

static ALLOC_HINT: AtomicU32 = AtomicU32::new(2);

/// The first free cluster at or after `from`, wrapping round to the start.
fn find_free_cluster(root: RootInfo, from: u32) -> Option<u32> {
    let clusters = (root.volume_end_lba - root.data_lba) / root.sectors_per_cluster.max(1);
    let last = clusters + 1;
    let from = from.clamp(2, last);
    for (start, end) in [(from, last), (2, from.saturating_sub(1))] {
        if start > end { continue; }
        if !root.fat16 && !root.fat32 {
            for cluster in start..=end {
                if fat_next(root, cluster)? == 0 { return Some(cluster); }
            }
            continue;
        }
        let size = if root.fat32 { 4 } else { 2 };
        let per_sector = 512 / size;
        let mut cluster = start;
        while cluster <= end {
            let mut data = [0u8; 512];
            if !sector_read(root, root.fat_lba + cluster * size / 512, &mut data) { return None; }
            let mut slot = (cluster * size % 512 / size) as usize;
            while slot < per_sector as usize && cluster <= end {
                let at = slot * size as usize;
                let free = if root.fat32 {
                    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]) & 0x0fff_ffff == 0
                } else { data[at] == 0 && data[at + 1] == 0 };
                if free { return Some(cluster); }
                slot += 1;
                cluster += 1;
            }
        }
    }
    None
}

/// Writes `content` into a new cluster chain (one cluster even when empty)
/// and returns its first cluster. Nothing points at the chain yet.
pub(crate) fn write_chain(root: RootInfo, content: &[u8]) -> Option<u32> {
    let spc = root.sectors_per_cluster.max(1);
    let cluster_bytes = spc as usize * 512;
    let required = content.len().max(1).div_ceil(cluster_bytes);
    let mut first = 0u32;
    let mut previous = 0u32;
    let mut candidate = ALLOC_HINT.load(Ordering::Relaxed);
    for index in 0..required {
        let Some(cluster) = find_free_cluster(root, candidate) else {
            if first != 0 { release_chain(root, first); }
            return None;
        };
        candidate = cluster + 1;
        for sector in 0..spc as usize {
            let mut data = [0u8; 512];
            let start = index * cluster_bytes + sector * 512;
            let end = content.len().min(start + 512);
            if end > start { data[..end - start].copy_from_slice(&content[start..end]); }
            let lba = root.data_lba + (cluster - 2) * spc + sector as u32;
            if !sector_write(root, lba, &data) { return None; }
        }
        // Mark it used straight away so the scan skips it, then link it in.
        if !fat_set(root, cluster, root.eoc()) { return None; }
        if previous != 0 && !fat_set(root, previous, cluster) { return None; }
        if first == 0 { first = cluster; }
        previous = cluster;
    }
    ALLOC_HINT.store(candidate, Ordering::Relaxed);
    fsinfo_adjust(root, -(required as i64), candidate);
    Some(first)
}

/// Writes (or replaces) a root-directory file of any size that fits the volume.
/// The new cluster chain is fully written before the directory entry points
/// at it, and the old chain is only released afterwards.
pub(crate) fn save_file(root: RootInfo, name: &[u8; 11], content: &[u8]) -> bool {
    let existing = find_file(root, name);
    let Some(first) = write_chain(root, content) else { return false };
    let mut done = false;
    let mut failed = false;
    walk_directory(root, 0, &mut |lba| {
        let mut directory = [0u8; 512];
        if !sector_read(root, lba, &mut directory) { failed = true; return false; }
        for slot in 0..16 {
            let at = slot * 32;
            let entry = &mut directory[at..at + 32];
            if &entry[..11] == name || (existing.is_none() && (entry[0] == 0 || entry[0] == 0xe5)) {
                entry[..11].copy_from_slice(name);
                entry[11] = 0x20;
                set_entry_cluster(root, entry, first);
                entry[28..32].copy_from_slice(&(content.len() as u32).to_le_bytes());
                if !sector_write(root, lba, &directory) { failed = true; return false; }
                done = true;
                return false;
            }
        }
        true
    });
    if done && !failed {
        if let Some(old) = existing { release_chain(root, old.first_cluster); }
        return true;
    }
    if !done && !failed && existing.is_none() {
        // The root directory is full: add a free slot and try once more.
        if add_entry(root, 0, name, 0x20, first, content.len() as u32) { return true; }
    }
    release_chain(root, first);
    false
}

/// Adds a directory entry to the first free slot of `directory` (0 is the
/// root). A directory kept in clusters grows by a cluster when it is full.
pub(crate) fn add_entry(root: RootInfo, directory: u32, name: &[u8; 11], attributes: u8,
                        first_cluster: u32, size: u32) -> bool {
    let mut placed = false;
    let mut failed = false;
    let mut last_cluster = 0u32;
    walk_directory(root, directory, &mut |lba| {
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { failed = true; return false; }
        for slot in 0..16 {
            let at = slot * 32;
            if data[at] == 0 || data[at] == 0xe5 {
                let entry = &mut data[at..at + 32];
                entry.fill(0);
                entry[..11].copy_from_slice(name);
                entry[11] = attributes;
                set_entry_cluster(root, entry, first_cluster);
                entry[28..32].copy_from_slice(&size.to_le_bytes());
                if !sector_write(root, lba, &data) { failed = true; }
                placed = true;
                return false;
            }
        }
        if root.sectors_per_cluster > 0 {
            last_cluster = (lba - root.data_lba) / root.sectors_per_cluster + 2;
        }
        true
    });
    if placed { return !failed; }
    if failed || (directory == 0 && !root.fat32) || last_cluster < 2 { return false; }
    // Full: chain a new, empty cluster on and put the entry at its start.
    let Some(fresh) = write_chain(root, &[]) else { return false };
    if !fat_set(root, last_cluster, fresh) { return false; }
    add_entry(root, directory, name, attributes, first_cluster, size)
}

/// Creates a folder in `parent` (0 is the root) and returns its first cluster.
pub(crate) fn make_directory(root: RootInfo, parent: u32, name: &[u8; 11]) -> Option<u32> {
    let cluster = write_chain(root, &[])?;
    let mut data = [0u8; 512];
    for (slot, (entry_name, target)) in [(b".          ", cluster), (b"..         ", parent)]
        .into_iter().enumerate() {
        let at = slot * 32;
        data[at..at + 11].copy_from_slice(entry_name);
        data[at + 11] = 0x10;
        set_entry_cluster(root, &mut data[at..at + 32], target);
    }
    let lba = root.data_lba + (cluster - 2) * root.sectors_per_cluster.max(1);
    if !sector_write(root, lba, &data) || !add_entry(root, parent, name, 0x10, cluster, 0) {
        release_chain(root, cluster);
        return None;
    }
    Some(cluster)
}

/// Removes a root-directory file and frees its clusters.
pub(crate) fn delete_file(root: RootInfo, name: &[u8; 11]) -> bool {
    delete_entry(root, 0, name)
}

/// Removes a file, or an empty folder, from a directory (0 = the root) and
/// frees its clusters.
pub(crate) fn delete_entry(root: RootInfo, directory: u32, name: &[u8; 11]) -> bool {
    let Some(file) = find_in(root, directory, name) else { return false };
    if file.attributes & 0x10 != 0 && directory_count(root, file.first_cluster) != 0 { return false; }
    let mut removed = false;
    let mut failed = false;
    walk_directory(root, directory, &mut |lba| {
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { failed = true; return false; }
        for slot in 0..16 {
            let at = slot * 32;
            if &data[at..at + 11] == name {
                data[at] = 0xe5;
                if !sector_write(root, lba, &data) { failed = true; }
                removed = true;
                return false;
            }
        }
        true
    });
    if !removed || failed { return false; }
    release_chain(root, file.first_cluster);
    true
}

/// Sector count of the primary-master ATA disk (LBA28), straight from IDENTIFY.
fn ide_identify_sectors() -> Option<u32> {
    outb(0x1f6, 0xa0);
    for port in 0x1f2..=0x1f5 { outb(port, 0); }
    outb(0x1f7, 0xec);
    if inb(0x1f7) == 0 { return None; }
    for _ in 0..1_000_000 {
        let status = inb(0x1f7);
        if status & 0x01 != 0 { return None; }
        if status & 0x88 == 0x08 {
            let mut words = [0u16; 256];
            for word in words.iter_mut() { *word = inw(0x1f0); }
            remember_disk_model(&|index| words[index]);
            let sectors = words[60] as u32 | (words[61] as u32) << 16;
            return (sectors != 0).then_some(sectors);
        }
    }
    None
}
