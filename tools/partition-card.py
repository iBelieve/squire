#!/usr/bin/env python3
"""Make an image of an SD card with Squire's storage on it, and room for the
files that a Raspberry Pi boots from. For tools/make-pi-card.sh.

    tools/partition-card.py CARD STORAGE [BOOT_MIB]

CARD is the image to make. STORAGE is an image of the disk Squire keeps its
files on. It gets a partition with a type of Squire's own, by which the SD
card's driver knows it (lib/disk): the driver never touches another one.
With BOOT_MIB, an empty partition of so many MiB comes first, 1 MiB into the
card.

The card has a GPT (UEFI 2.10, chapter 5), which the Raspberry Pi 4's
firmware reads too.
"""

import struct
import sys
import uuid
import zlib

SECTOR = 512
MIB = 1 << 20

# What Windows and macOS call a partition with an ordinary file system. The
# firmware looks for its files on one of these.
BASIC_DATA = uuid.UUID("ebd0a0a2-b9e5-4433-87c0-68b6b72699c7")
SQUIRE_STORAGE = uuid.UUID("c4b8200c-20dc-4db0-95a6-5f16762073e8")

ENTRIES = 128
ENTRY_SIZE = 128
TABLE_SECTORS = ENTRIES * ENTRY_SIZE // SECTOR


def unique(name):
    """A GUID that is the same each time, so that images are too."""
    return uuid.uuid5(SQUIRE_STORAGE, name)


def header(at, other, table_at, table, sectors):
    """The GPT header in sector `at`, whose copy is in sector `other`."""

    def pack(checksum):
        return struct.pack(
            "<8sIIIIQQQQ16sQIII",
            b"EFI PART",
            0x10000,
            92,
            checksum,
            0,
            at,
            other,
            2 + TABLE_SECTORS,
            sectors - 2 - TABLE_SECTORS,
            unique("card").bytes_le,
            table_at,
            ENTRIES,
            ENTRY_SIZE,
            zlib.crc32(table),
        )

    return pack(zlib.crc32(pack(0)))


def main():
    if len(sys.argv) not in (3, 4):
        sys.exit("usage: partition-card.py CARD STORAGE [BOOT_MIB]")
    card_path, storage_path = sys.argv[1:3]
    boot_size = int(sys.argv[3]) * MIB if len(sys.argv) == 4 else 0

    with open(storage_path, "rb") as storage, open(card_path, "wb") as card:
        storage_size = storage.seek(0, 2)
        storage.seek(0)
        if storage_size == 0 or storage_size % MIB != 0:
            sys.exit(f"partition-card.py: {storage_path} is not of whole MiB")

        partitions = []
        if boot_size:
            partitions.append((BASIC_DATA, "Squire boot", MIB, boot_size))
        storage_start = MIB + boot_size
        partitions.append((SQUIRE_STORAGE, "Squire storage", storage_start, storage_size))

        # The last MiB is for the copy of the table.
        size = storage_start + storage_size + MIB
        sectors = size // SECTOR
        card.truncate(size)

        table = b"".join(
            struct.pack(
                "<16s16sQQQ72s",
                kind.bytes_le,
                unique(name).bytes_le,
                start // SECTOR,
                (start + length) // SECTOR - 1,
                0,
                name.encode("utf-16-le"),
            )
            for kind, name, start, length in partitions
        ).ljust(ENTRIES * ENTRY_SIZE, b"\0")

        # An old-style table that says the whole card is taken, by type 0xee.
        card.seek(446)
        card.write(struct.pack("<B3sB3sII", 0, b"\0\2\0", 0xEE, b"\xff\xff\xff", 1, sectors - 1))
        card.seek(510)
        card.write(b"\x55\xaa")

        last = sectors - 1
        for at, other, table_at in ((1, last, 2), (last, 1, last - TABLE_SECTORS)):
            card.seek(at * SECTOR)
            card.write(header(at, other, table_at, table, sectors))
            card.seek(table_at * SECTOR)
            card.write(table)

        # Without what is zero, which the image has already.
        at = storage_start
        while block := storage.read(MIB):
            if block.strip(b"\0"):
                card.seek(at)
                card.write(block)
            at += len(block)


if __name__ == "__main__":
    main()
