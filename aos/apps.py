"""Stage the starter files (README and the DOCS folder) into the FAT12 seed."""

import struct
from pathlib import Path


def _set_fat12(image, fat_start, cluster, value):
    offset = fat_start + cluster * 3 // 2
    pair = int.from_bytes(image[offset:offset + 2], "little")
    pair = ((pair & 0x000f) | (value << 4)) if cluster & 1 else \
           ((pair & 0xf000) | value)
    image[offset:offset + 2] = pair.to_bytes(2, "little")


def install_demo_folder(image_path: Path, volume_offset=0):
    """Add a small FAT12 subdirectory for File Manager navigation tests."""
    image = bytearray(image_path.read_bytes())
    reserved = struct.unpack_from("<H", image, volume_offset + 14)[0]
    fat_count = image[volume_offset + 16]
    fat_sectors = struct.unpack_from("<H", image, volume_offset + 22)[0]
    root_entries = struct.unpack_from("<H", image, volume_offset + 17)[0]
    total_sectors = struct.unpack_from("<H", image, volume_offset + 19)[0]
    if not total_sectors:
        total_sectors = struct.unpack_from("<I", image, volume_offset + 32)[0]
    root_start = volume_offset + (reserved + fat_count * fat_sectors) * 512
    data_sector = reserved + fat_count * fat_sectors + (root_entries * 32 + 511) // 512
    slot = None
    for at in range(root_start, root_start + root_entries * 32, 32):
        if image[at:at + 11] == b"DOCS       ":
            return
        if slot is None and image[at] in (0, 0xe5):
            slot = at
    if slot is None:
        raise ValueError("no FAT12 root entry for DOCS")
    free = []
    fat_start = volume_offset + reserved * 512
    for candidate in range(2, total_sectors - data_sector + 2):
        offset = fat_start + candidate * 3 // 2
        pair = int.from_bytes(image[offset:offset + 2], "little")
        value = pair >> 4 if candidate & 1 else pair & 0xfff
        if value == 0:
            free.append(candidate)
            if len(free) == 2:
                break
    if len(free) != 2:
        raise ValueError("no free clusters for DOCS")
    folder, guide = free
    for copy in range(fat_count):
        start = volume_offset + (reserved + copy * fat_sectors) * 512
        _set_fat12(image, start, folder, 0xfff)
        _set_fat12(image, start, guide, 0xfff)

    def entry(name, attr, cluster, size=0):
        record = bytearray(32)
        record[:11] = name
        record[11] = attr
        struct.pack_into("<H", record, 26, cluster)
        struct.pack_into("<I", record, 28, size)
        return record

    content = b"AOS can browse FAT12 folders.\r\n"
    image[slot:slot + 32] = entry(b"DOCS       ", 0x10, folder)
    at = volume_offset + (data_sector + folder - 2) * 512
    image[at:at + 32] = entry(b".          ", 0x10, folder)
    image[at + 32:at + 64] = entry(b"..         ", 0x10, 0)
    image[at + 64:at + 96] = entry(b"GUIDE   TXT", 0x20, guide, len(content))
    at = volume_offset + (data_sector + guide - 2) * 512
    image[at:at + len(content)] = content
    image_path.write_bytes(image)
