//! The partition table of the disks that `disk` makes: a GUID partition
//! table (UEFI specification 2.10, chapter 5), with one partition, of
//! Squire's own kind. The `disks` component (`system/disks`) finds it by
//! that, and gives the store nothing else of the disk.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::ops::Range;
use wasmtime::Result;

const MIB: u64 = 1 << 20;

const SECTOR: u64 = 512;

/// `c4b8200c-20dc-4db0-95a6-5f16762073e8`, the kind of the partition that
/// holds Squire's storage (`SQUIRE` in `lib/disk`), as a table has it: the
/// first three parts have their lowest byte first.
const SQUIRE: [u8; 16] = [
    0x0c, 0x20, 0xb8, 0xc4, 0xdc, 0x20, 0xb0, 0x4d, 0x95, 0xa6, 0x5f, 0x16, 0x76, 0x20, 0x73, 0xe8,
];

/// The name each disk and partition has to itself. These are always the
/// same, so that images are too.
const DISK_ID: [u8; 16] = *b"Squire\0\x40\x80 disk 1";
const PARTITION_ID: [u8; 16] = *b"Squire\0\x40\x80 part 1";

/// How many entries a table has room for, and how large each is: what the
/// specification asks for at least.
const ENTRIES: usize = 128;
const ENTRY_SIZE: usize = 128;
const TABLE_SECTORS: u64 = (ENTRIES * ENTRY_SIZE) as u64 / SECTOR;

/// Make the empty file `disk` a disk with a partition of `mib` MiB for
/// Squire. Returns which of its bytes the partition has.
pub fn write(mut disk: &File, mib: u64) -> Result<Range<u64>> {
    // Partitions start at whole MiB, by custom, so the first and the last
    // are for the table and its copy.
    let partition = MIB..MIB + mib * MIB;
    let size = partition.end + MIB;
    disk.set_len(size)?;
    let last = size / SECTOR - 1;

    let mut table = vec![0; ENTRIES * ENTRY_SIZE];
    table[..16].copy_from_slice(&SQUIRE);
    table[16..32].copy_from_slice(&PARTITION_ID);
    table[32..40].copy_from_slice(&(partition.start / SECTOR).to_le_bytes());
    table[40..48].copy_from_slice(&(partition.end / SECTOR - 1).to_le_bytes());
    for (at, unit) in table[56..128].chunks_mut(2).zip("Squire".encode_utf16()) {
        at.copy_from_slice(&unit.to_le_bytes());
    }

    let mut put = |sector: u64, data: &[u8]| -> Result<()> {
        disk.seek(SeekFrom::Start(sector * SECTOR))?;
        Ok(disk.write_all(data)?)
    };
    put(0, &old_table(last))?;
    for (here, other, table_at) in [(1, last, 2), (last, 1, last - TABLE_SECTORS)] {
        put(here, &header(here, other, table_at, &table, last))?;
        put(table_at, &table)?;
    }
    Ok(partition)
}

/// A table of the older kind (MBR) that says the whole disk, up to the
/// sector `last`, is taken: for programs that do not know of the new one.
fn old_table(last: u64) -> [u8; SECTOR as usize] {
    let mut sector = [0; SECTOR as usize];
    let entry = &mut sector[446..462];
    entry[1..4].copy_from_slice(&[0, 2, 0]);
    entry[4] = 0xee;
    entry[5..8].copy_from_slice(&[0xff; 3]);
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    let sectors = u32::try_from(last).unwrap_or(u32::MAX);
    entry[12..16].copy_from_slice(&sectors.to_le_bytes());
    sector[510..].copy_from_slice(&[0x55, 0xaa]);
    sector
}

/// The header in the sector `here`, of the entries `table` in `table_at`.
/// Its copy is in `other`, and the disk's last sector is `last`.
fn header(here: u64, other: u64, table_at: u64, table: &[u8], last: u64) -> Vec<u8> {
    let mut header = b"EFI PART".to_vec();
    // The version, the header's size, its checksum (later) and a gap.
    for n in [0x10000, 92, 0, 0] {
        header.extend(u32::to_le_bytes(n));
    }
    // The sectors partitions can have are those between the two copies.
    for n in [here, other, 2 + TABLE_SECTORS, last - TABLE_SECTORS - 1] {
        header.extend(n.to_le_bytes());
    }
    header.extend(DISK_ID);
    header.extend(table_at.to_le_bytes());
    for n in [ENTRIES as u32, ENTRY_SIZE as u32, crc32fast::hash(table)] {
        header.extend(n.to_le_bytes());
    }
    let checksum = crc32fast::hash(&header);
    header[16..20].copy_from_slice(&checksum.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    /// `sfdisk` (from fdisk) finds the partition, and nothing wrong with the
    /// table or its copy. Without it the test is skipped, unless
    /// `SQUIRE_REQUIRE_JUDGES=1` (as in CI).
    #[test]
    fn sfdisk_reads_the_table() {
        let Some(sfdisk) = crate::disk::find("sfdisk") else {
            assert!(
                std::env::var_os("SQUIRE_REQUIRE_JUDGES").is_none(),
                "sfdisk not found: install fdisk"
            );
            eprintln!("skipped: sfdisk not found");
            return;
        };
        let path = std::env::temp_dir().join(format!("squire-gpt-{}.img", std::process::id()));
        let partition = write(&File::create(&path).unwrap(), 64).unwrap();
        let run = |option: &str| {
            let output = Command::new(&sfdisk).arg(option).arg(&path).output().unwrap();
            let text = [output.stdout, output.stderr].concat();
            (
                output.status.success(),
                String::from_utf8_lossy(&text).into_owned(),
            )
        };
        let (verify, dump) = (run("--verify"), run("--dump"));
        fs::remove_file(&path).unwrap();
        assert_eq!(partition, MIB..65 * MIB);
        assert!(
            verify.0 && verify.1.contains("No errors detected"),
            "{}",
            verify.1
        );
        for want in [
            "label: gpt",
            "start=        2048, size=      131072, type=C4B8200C-20DC-4DB0-95A6-5F16762073E8",
            "name=\"Squire\"",
        ] {
            assert!(dump.1.contains(want), "no {want} in {}", dump.1);
        }
    }
}
