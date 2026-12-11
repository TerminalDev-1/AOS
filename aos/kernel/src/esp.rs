//! The EFI system partition written by AOS Setup (FAT16, 1 KiB clusters,
//! BOOTX64.EFI in \\EFI\\BOOT), and replacing its boot loader in place.

use super::*;

const PARTITION_START: u32 = 2048;
const FAT_SECTORS: u32 = 128;
const ROOT_SECTORS: u32 = 32;
const CLUSTER_SECTORS: u32 = 2;
const FAT_LBA: u32 = PARTITION_START + 1;
const DATA_LBA: u32 = PARTITION_START + 1 + 2 * FAT_SECTORS + ROOT_SECTORS;
const BOOT_DIRECTORY_CLUSTER: u32 = 3;
/// The loader alternates between two regions, so the old copy stays intact
/// until the new one is complete.
const REGIONS: [u32; 2] = [4, 16384];
const CLUSTERS: u32 = 32000;

fn cluster_lba(cluster: u32) -> u32 { DATA_LBA + (cluster - 2) * CLUSTER_SECTORS }

/// Sets FAT entries `first..first + count` (both FATs): a chain when `chain`,
/// free otherwise.
fn set_chain(first: u32, count: u32, chain: bool) -> bool {
    let last = first + count;
    let mut sector_index = first / 256;
    while sector_index * 256 < last {
        for copy in 0..2 {
            let lba = FAT_LBA + copy * FAT_SECTORS + sector_index;
            let mut fat = [0u8; 512];
            if !ata_read_sector_raw(lba, &mut fat) { return false; }
            for slot in 0..256u32 {
                let entry = sector_index * 256 + slot;
                if entry < first || entry >= last { continue; }
                let value: u16 = if !chain { 0 } else if entry + 1 < last { (entry + 1) as u16 } else { 0xffff };
                fat[slot as usize * 2..slot as usize * 2 + 2].copy_from_slice(&value.to_le_bytes());
            }
            if !ata_write_sector_raw(lba, &fat) { return false; }
        }
        sector_index += 1;
    }
    true
}

/// Writes a new BOOTX64.EFI of `size` bytes, filled 32 KiB at a time by
/// `fetch(offset, chunk)`. Only for an EFI partition AOS Setup created.
pub(crate) fn replace_loader(size: usize, mut fetch: impl FnMut(usize, &mut [u8]) -> bool) -> bool {
    let mut boot = [0u8; 512];
    if !ata_read_sector_raw(PARTITION_START, &mut boot) || &boot[43..54] != b"AOS EFI    "
        || &boot[54..62] != b"FAT16   " {
        serial_write(b"AOS Update: not an AOS Setup EFI partition, keeping the loader\r\n");
        return false;
    }
    let directory_lba = cluster_lba(BOOT_DIRECTORY_CLUSTER);
    let mut directory = [0u8; 512];
    if !ata_read_sector_raw(directory_lba, &mut directory) { return false; }
    let Some(slot) = (0..16).find(|slot| &directory[slot * 32..slot * 32 + 11] == b"BOOTX64 EFI") else {
        return false;
    };
    let at = slot * 32;
    let old_first = u16::from_le_bytes([directory[at + 26], directory[at + 27]]) as u32;
    let old_size = u32::from_le_bytes(directory[at + 28..at + 32].try_into().unwrap_or([0; 4]));
    let old_count = old_size.div_ceil(512 * CLUSTER_SECTORS);
    let first = if old_first < REGIONS[1] { REGIONS[1] } else { REGIONS[0] };
    let count = (size as u32).div_ceil(512 * CLUSTER_SECTORS);
    if first + count > CLUSTERS || (first == REGIONS[0] && first + count > REGIONS[1]) { return false; }

    // 1. The new loader's data, into clusters the old one does not use.
    let mut chunk = [0u8; 32768];
    let mut offset = 0usize;
    while offset < size {
        let length = (size - offset).min(chunk.len());
        if !fetch(offset, &mut chunk[..length]) { return false; }
        if offset == 0 && &chunk[..2] != b"MZ" { return false; }
        let mut written = 0;
        while written < length {
            let mut sector = [0u8; 512];
            let n = (length - written).min(512);
            sector[..n].copy_from_slice(&chunk[written..written + n]);
            let index = ((offset + written) / 512) as u32;
            let lba = cluster_lba(first + index / CLUSTER_SECTORS) + index % CLUSTER_SECTORS;
            if !ata_write_sector_raw(lba, &sector) { return false; }
            written += n;
        }
        offset += length;
    }
    // 2. Its FAT chain. 3. Switch the directory entry. 4. Free the old copy.
    if !set_chain(first, count, true) { return false; }
    directory[at + 26..at + 28].copy_from_slice(&(first as u16).to_le_bytes());
    directory[at + 28..at + 32].copy_from_slice(&(size as u32).to_le_bytes());
    if !ata_write_sector_raw(directory_lba, &directory) { return false; }
    if old_first >= 2 && old_count > 0 { let _ = set_chain(old_first, old_count, false); }
    true
}
