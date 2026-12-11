//! Disk sector access (AHCI when the PC has it, legacy IDE otherwise) and the
//! FAT12 volume used for files and AIS programs.

use super::*;
use core::sync::atomic::{AtomicBool as SpaceFlag, AtomicU8};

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
    if root.fat16 {
        let mut cluster = 0u32;
        'sectors: for sector in 0..root.fat_size {
            let mut data = [0u8; 512];
            if !sector_read(root, root.fat_lba + sector, &mut data) { return None; }
            for slot in 0..256 {
                if cluster >= clusters + 2 { break 'sectors; }
                if cluster >= 2 && data[slot * 2] == 0 && data[slot * 2 + 1] == 0 { free += 1; }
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
}

pub(crate) const SOURCE_RUNNING: u8 = 0;
pub(crate) const SOURCE_DISK: u8 = 1;
pub(crate) const SOURCE_SEED: u8 = 2;

impl RootInfo {
    /// The first cluster value that marks the end of a chain.
    fn chain_end(self) -> u16 { if self.fat16 { 0xfff8 } else { 0xff8 } }
    /// The value written to end a chain.
    fn eoc(self) -> u16 { if self.fat16 { 0xffff } else { 0x0fff } }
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
    pub(crate) first_cluster: u16,
    pub(crate) size: u32,
}

#[allow(dead_code)] // for the redesigned program runtime
pub(crate) const AIS64_MAGIC: &[u8; 8] = b"AIS64\0\x01\0";

#[allow(dead_code)] // for the redesigned program runtime
pub(crate) fn run_ais64(root: RootInfo, file: FileEntry, runtime: Option<&mut user::Runtime>,
             output: &mut [u8; 256]) -> Option<usize> {
    if file.size < 17 || file.size > 4096 { return None; }
    let mut image = [0u8; 4096];
    let count = read_file(root, file, &mut image);
    if count != file.size as usize || &image[..8] != AIS64_MAGIC { return None; }
    let length = u32::from_le_bytes(image[8..12].try_into().ok()?) as usize;
    let entry = u32::from_le_bytes(image[12..16].try_into().ok()?) as usize;
    if length == 0 || length > count - 16 || entry >= length { return None; }
    runtime?.run(&image[16..16 + length], entry, output)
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
    let reserved = u16::from_le_bytes([boot[14], boot[15]]) as u32;
    let fat_size = u16::from_le_bytes([boot[22], boot[23]]) as u32;
    let entries = u16::from_le_bytes([boot[17], boot[18]]) as u32;
    let root_lba = volume_lba + reserved + boot[16] as u32 * fat_size;
    let root_sectors = (entries * 32).div_ceil(512);
    let total16 = u16::from_le_bytes([boot[19], boot[20]]) as u32;
    let total_sectors = if total16 != 0 { total16 }
        else { u32::from_le_bytes([boot[32], boot[33], boot[34], boot[35]]) };
    let mut count = 0usize;
    for sector in 0..root_sectors {
        let mut data = [0u8; 512];
        if !read(root_lba + sector, &mut data) {
            return None;
        }
        for slot in 0..16 {
            let entry = &data[slot * 32..slot * 32 + 32];
            if entry[0] == 0 { break; }
            if entry[0] != 0xe5 && entry[11] != 0x0f && entry[11] & 0x08 == 0 {
                count += 1;
            }
        }
    }
    Some(RootInfo {
        fat_lba: volume_lba + reserved,
        fat_size,
        fat_count: boot[16] as u32,
        lba: root_lba,
        sectors: root_sectors,
        data_lba: root_lba + root_sectors,
        volume_end_lba: volume_lba + total_sectors,
        sectors_per_cluster: boot[13] as u32,
        entries: count,
        source,
        fat16: &boot[54..62] == b"FAT16   ",
    })
}

pub(crate) fn file_at(root: RootInfo, wanted: usize) -> Option<FileEntry> {
    let mut index = 0usize;
    for sector in 0..root.sectors {
        let mut data = [0u8; 512];
        if !sector_read(root, root.lba + sector, &mut data) { return None; }
        for slot in 0..16 {
            let entry = &data[slot * 32..slot * 32 + 32];
            if entry[0] == 0 { return None; }
            if entry[0] == 0xe5 || entry[11] == 0x0f || entry[11] & 0x08 != 0 { continue; }
            if index == wanted {
                let mut name = [0u8; 11];
                name.copy_from_slice(&entry[..11]);
                return Some(FileEntry {
                    name,
                    attributes: entry[11],
                    first_cluster: u16::from_le_bytes([entry[26], entry[27]]),
                    size: u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]),
                });
            }
            index += 1;
        }
    }
    None
}

pub(crate) fn file_at_directory(root: RootInfo, directory: u16, wanted: usize) -> Option<FileEntry> {
    if directory == 0 { return file_at(root, wanted); }
    let mut cluster = directory;
    let mut index = 0usize;
    let limit = (root.volume_end_lba - root.data_lba) / root.sectors_per_cluster;
    for _ in 0..limit {
        if !(2..root.chain_end()).contains(&cluster) { return None; }
        for sector in 0..root.sectors_per_cluster {
            let mut data = [0u8; 512];
            let lba = root.data_lba + (cluster as u32 - 2) * root.sectors_per_cluster + sector;
            if !sector_read(root, lba, &mut data) { return None; }
            for slot in 0..16 {
                let entry = &data[slot * 32..slot * 32 + 32];
                if entry[0] == 0 { return None; }
                if entry[0] == b'.' || entry[0] == 0xe5 ||
                    entry[11] == 0x0f || entry[11] & 0x08 != 0 { continue; }
                if index == wanted {
                    let mut name = [0u8; 11];
                    name.copy_from_slice(&entry[..11]);
                    return Some(FileEntry {
                        name,
                        attributes: entry[11],
                        first_cluster: u16::from_le_bytes([entry[26], entry[27]]),
                        size: u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]),
                    });
                }
                index += 1;
            }
        }
        cluster = fat_next(root, cluster)?;
    }
    None
}

pub(crate) fn directory_count(root: RootInfo, directory: u16) -> usize {
    if directory == 0 { return root.entries; }
    let mut count = 0usize;
    while file_at_directory(root, directory, count).is_some() { count += 1; }
    count
}

pub(crate) fn find_file(root: RootInfo, name: &[u8; 11]) -> Option<FileEntry> {
    for index in 0..root.entries {
        let file = file_at(root, index)?;
        if &file.name == name { return Some(file); }
    }
    None
}

pub(crate) fn fat_next(root: RootInfo, cluster: u16) -> Option<u16> {
    if root.fat16 {
        let offset = cluster as u32 * 2;
        let mut data = [0u8; 512];
        if !sector_read(root, root.fat_lba + offset / 512, &mut data) { return None; }
        let at = (offset % 512) as usize;
        return Some(u16::from_le_bytes([data[at], data[at + 1]]));
    }
    let offset = cluster as u32 * 3 / 2;
    let mut data = [0u8; 512];
    if !sector_read(root, root.fat_lba + offset / 512, &mut data) { return None; }
    let pos = (offset % 512) as usize;
    let low = data[pos];
    let high = if pos == 511 {
        if !sector_read(root, root.fat_lba + offset / 512 + 1, &mut data) { return None; }
        data[0]
    } else { data[pos + 1] };
    let pair = u16::from_le_bytes([low, high]);
    Some(if cluster & 1 == 0 { pair & 0x0fff } else { pair >> 4 })
}

pub(crate) fn read_file(root: RootInfo, file: FileEntry, output: &mut [u8]) -> usize {
    let mut cluster = file.first_cluster;
    let mut total = 0usize;
    let limit = (file.size as usize).min(output.len());
    while total < limit && (2..root.chain_end()).contains(&cluster) {
        for sector in 0..root.sectors_per_cluster {
            if total >= limit { break; }
            let mut data = [0u8; 512];
            let lba = root.data_lba + (cluster as u32 - 2) * root.sectors_per_cluster + sector;
            if !sector_read(root, lba, &mut data) { return total; }
            let n = (limit - total).min(512);
            output[total..total + n].copy_from_slice(&data[..n]);
            total += n;
        }
        cluster = match fat_next(root, cluster) { Some(next) => next, None => break };
    }
    total
}

pub(crate) fn fat_set(root: RootInfo, cluster: u16, value: u16) -> bool {
    SPACE_VALID.store(false, Ordering::Relaxed);
    if root.fat16 {
        let offset = cluster as u32 * 2;
        let at = (offset % 512) as usize;
        for copy in 0..root.fat_count {
            let lba = root.fat_lba + copy * root.fat_size + offset / 512;
            let mut data = [0u8; 512];
            if !sector_read(root, lba, &mut data) { return false; }
            data[at..at + 2].copy_from_slice(&value.to_le_bytes());
            if !sector_write(root, lba, &data) { return false; }
        }
        return true;
    }
    let offset = cluster as u32 * 3 / 2;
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

/// Frees a cluster chain.
fn release_chain(root: RootInfo, start: u16) {
    let clusters = (root.volume_end_lba - root.data_lba) / root.sectors_per_cluster.max(1);
    let mut current = start;
    for _ in 0..clusters {
        if !(2..root.chain_end()).contains(&current) { break; }
        let next = fat_next(root, current).unwrap_or(root.eoc());
        if !fat_set(root, current, 0) { break; }
        current = next;
    }
}

/// Writes `content` into a new cluster chain (one cluster even when empty)
/// and returns its first cluster. Nothing points at the chain yet.
pub(crate) fn write_chain(root: RootInfo, content: &[u8]) -> Option<u16> {
    let spc = root.sectors_per_cluster.max(1);
    let cluster_bytes = spc as usize * 512;
    let required = content.len().max(1).div_ceil(cluster_bytes);
    let clusters = (root.volume_end_lba - root.data_lba) / spc;
    let mut first = 0u16;
    let mut previous = 0u16;
    let mut candidate = 2u32;
    for index in 0..required {
        while candidate < clusters + 2 && fat_next(root, candidate as u16) != Some(0) {
            candidate += 1;
        }
        if candidate >= clusters + 2 {
            if first != 0 { release_chain(root, first); }
            return None;
        }
        let cluster = candidate as u16;
        candidate += 1;
        for sector in 0..spc as usize {
            let mut data = [0u8; 512];
            let start = index * cluster_bytes + sector * 512;
            let end = content.len().min(start + 512);
            if end > start { data[..end - start].copy_from_slice(&content[start..end]); }
            let lba = root.data_lba + (cluster as u32 - 2) * spc + sector as u32;
            if !sector_write(root, lba, &data) { return None; }
        }
        // Mark it used straight away so the scan skips it, then link it in.
        if !fat_set(root, cluster, root.eoc()) { return None; }
        if previous != 0 && !fat_set(root, previous, cluster) { return None; }
        if first == 0 { first = cluster; }
        previous = cluster;
    }
    Some(first)
}

/// Writes (or replaces) a root-directory file of any size that fits the volume.
/// The new cluster chain is fully written before the directory entry points
/// at it, and the old chain is only released afterwards.
pub(crate) fn save_file(root: RootInfo, name: &[u8; 11], content: &[u8]) -> bool {
    let existing = find_file(root, name);
    let Some(first) = write_chain(root, content) else { return false };
    for sector in 0..root.sectors {
        let lba = root.lba + sector;
        let mut directory = [0u8; 512];
        if !sector_read(root, lba, &mut directory) { return false; }
        for slot in 0..16 {
            let at = slot * 32;
            let entry = &mut directory[at..at + 32];
            if &entry[..11] == name || (existing.is_none() && (entry[0] == 0 || entry[0] == 0xe5)) {
                entry[..11].copy_from_slice(name);
                entry[11] = 0x20;
                entry[26..28].copy_from_slice(&first.to_le_bytes());
                entry[28..32].copy_from_slice(&(content.len() as u32).to_le_bytes());
                if !sector_write(root, lba, &directory) { return false; }
                if let Some(old) = existing { release_chain(root, old.first_cluster); }
                return true;
            }
        }
    }
    release_chain(root, first);
    false
}

/// The LBA of a directory's `index`-th sector: the root directory region for
/// directory 0, otherwise along the folder's cluster chain.
fn directory_sector(root: RootInfo, directory: u16, index: u32) -> Option<u32> {
    if directory == 0 {
        return (index < root.sectors).then_some(root.lba + index);
    }
    let spc = root.sectors_per_cluster.max(1);
    let mut cluster = directory;
    for _ in 0..index / spc {
        cluster = fat_next(root, cluster)?;
    }
    (2..root.chain_end()).contains(&cluster)
        .then(|| root.data_lba + (cluster as u32 - 2) * spc + index % spc)
}

/// Adds a directory entry to the first free slot of `directory` (0 is the root).
pub(crate) fn add_entry(root: RootInfo, directory: u16, name: &[u8; 11], attributes: u8,
                        first_cluster: u16, size: u32) -> bool {
    let mut index = 0;
    while let Some(lba) = directory_sector(root, directory, index) {
        let mut data = [0u8; 512];
        if !sector_read(root, lba, &mut data) { return false; }
        for slot in 0..16 {
            let at = slot * 32;
            if data[at] == 0 || data[at] == 0xe5 {
                let entry = &mut data[at..at + 32];
                entry.fill(0);
                entry[..11].copy_from_slice(name);
                entry[11] = attributes;
                entry[26..28].copy_from_slice(&first_cluster.to_le_bytes());
                entry[28..32].copy_from_slice(&size.to_le_bytes());
                return sector_write(root, lba, &data);
            }
        }
        index += 1;
    }
    false
}

/// Creates a folder in `parent` (0 is the root) and returns its first cluster.
pub(crate) fn make_directory(root: RootInfo, parent: u16, name: &[u8; 11]) -> Option<u16> {
    let cluster = write_chain(root, &[])?;
    let mut data = [0u8; 512];
    for (slot, (entry_name, target)) in [(b".          ", cluster), (b"..         ", parent)]
        .into_iter().enumerate() {
        let at = slot * 32;
        data[at..at + 11].copy_from_slice(entry_name);
        data[at + 11] = 0x10;
        data[at + 26..at + 28].copy_from_slice(&target.to_le_bytes());
    }
    let lba = root.data_lba + (cluster as u32 - 2) * root.sectors_per_cluster.max(1);
    if !sector_write(root, lba, &data) || !add_entry(root, parent, name, 0x10, cluster, 0) {
        release_chain(root, cluster);
        return None;
    }
    Some(cluster)
}

/// Removes a root-directory file and frees its clusters.
pub(crate) fn delete_file(root: RootInfo, name: &[u8; 11]) -> bool {
    let Some(file) = find_file(root, name) else { return false };
    for sector in 0..root.sectors {
        let lba = root.lba + sector;
        let mut directory = [0u8; 512];
        if !sector_read(root, lba, &mut directory) { return false; }
        for slot in 0..16 {
            let at = slot * 32;
            if &directory[at..at + 11] == name {
                directory[at] = 0xe5;
                if !sector_write(root, lba, &directory) { return false; }
                let clusters = (root.volume_end_lba - root.data_lba) / root.sectors_per_cluster.max(1);
                let mut current = file.first_cluster;
                for _ in 0..clusters {
                    if !(2..root.chain_end()).contains(&current) { break; }
                    let next = fat_next(root, current).unwrap_or(root.eoc());
                    if !fat_set(root, current, 0) { return false; }
                    current = next;
                }
                return true;
            }
        }
    }
    false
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
