//! Disks whose first superblock is damaged: the library finds a copy, as
//! `e2fsck` does. It writes to such a disk only if it knows all that the first
//! one said, and never brings back what something else took the place of.

use crate::common::{Judges, judges, tools, write_sparse};
use crate::machine::{Op, crashes};
use crate::write::{Script, in_threads, kinds, same};
use crate::{Machine, Rng, read, run, tool, walk};
use squire_store::{MKE2FS_ARGS, SECTOR_SIZE};
use std::fs;
use std::process::Command;
use std::sync::Arc;

const START: usize = 1024;
const MAGIC: usize = START + 0x38;

const LOST: &str = "the file system's superblock is damaged: let e2fsck repair it before it is written to";
const NOT_YET: &str = "the file system's superblock is damaged, and its journal has changes that are not replayed: it cannot be read yet";
const NONE: &str = "the disk has no ext4 file system";

fn has_checksums(disk: &[u8]) -> bool {
    disk[START + 0x65] & 4 != 0
}

/// `disk` with other bits in `places`, a byte each.
fn flipped(disk: &Arc<Vec<u8>>, places: &[usize]) -> Arc<Vec<u8>> {
    let mut disk = disk.to_vec();
    for &at in places {
        disk[at] ^= 0x15;
    }
    Arc::new(disk)
}

/// Damage in what no copy has: the magic number, and how many blocks are free.
fn lost(disk: &Arc<Vec<u8>>) -> Arc<Vec<u8>> {
    flipped(disk, &[MAGIC, START + 0xc])
}

impl Judges {
    /// `disk` once the library opened it to write, with the first superblock
    /// damaged where a copy has the same. If that has no checksum, nothing says
    /// that the rest of it is right, so then this only has to do so if its
    /// journal has another. If not, or if it has no copy, this gives the disk
    /// opened with no damage.
    pub fn finds_superblock(&self, disk: &Arc<Vec<u8>>, what: &str) -> Arc<Vec<u8>> {
        // A disk with one block group has none.
        let damages = if copies(disk).is_empty() {
            vec![]
        } else {
            vec![
                (flipped(disk, &[MAGIC]), has_checksums(disk)),
                (lost(disk), false),
            ]
        };
        for (damaged, must) in damages {
            let mut machine = Machine::on(&damaged);
            match run(&mut machine, &["change"], what) {
                Ok(()) => {
                    self.check(&machine.data, false, what);
                    return machine.data;
                }
                Err(why) => {
                    assert!(!must, "{what}: {why}");
                    assert_eq!(why, LOST, "{what}");
                    assert!(machine.log.is_empty(), "{what}: it was written to");
                }
            }
        }
        let mut machine = Machine::on(disk);
        assert_eq!(run(&mut machine, &["change"], what), Ok(()), "{what}");
        machine.data
    }

    /// `disk` as `e2fsck` repairs it from its first copy of the superblock. It
    /// has to be told where that is, unless blocks have 4 KiB. `good` is the
    /// disk before it was damaged.
    fn repaired_from_copy(&self, disk: &[u8], good: &[u8]) -> Arc<Vec<u8>> {
        let path = self.dir.join("repaired.img");
        write_sparse(&path, disk);
        let block_size = START << good[START + 0x18];
        let copy = copies(good)[0] / block_size;
        let mut e2fsck = Command::new(&self.e2fsck);
        e2fsck.args(["-fy", "-b", &copy.to_string(), "-B", &block_size.to_string()]);
        tool(e2fsck.arg(&path), &[0, 1]);
        Arc::new(fs::read(&path).unwrap())
    }
}

/// Options for `mke2fs`, and how many megabytes have several block groups.
fn disks() -> Vec<(Vec<&'static str>, usize)> {
    let with = |rest: &[&'static str]| [&["-q", "-F", "-t", "ext4"], rest].concat();
    vec![
        (MKE2FS_ARGS.to_vec(), 160),
        (with(&["-b", "4096", "-O", "^metadata_csum"]), 160),
        (with(&["-b", "4096", "-O", "sparse_super2"]), 300),
        (with(&["-b", "1024"]), 32),
        (with(&["-b", "1024", "-O", "^metadata_csum,^64bit"]), 32),
        (with(&["-b", "1024", "-O", "sparse_super2,^resize_inode"]), 32),
        (
            with(&[
                "-b",
                "1024",
                "-O",
                "^sparse_super,^resize_inode,metadata_csum_seed",
            ]),
            32,
        ),
        // Groups of another size than `mke2fs` gives them.
        (with(&["-b", "2048", "-g", "8192"]), 64),
    ]
}

/// Every copy of the superblock on `disk`: where it is, but for the first. A
/// copy has its group's number: others, in the journal, are of the first.
fn copies(disk: &[u8]) -> Vec<usize> {
    let is_copy =
        |at: &usize| disk[*at + 0x38..*at + 0x3a] == [0x53, 0xef] && disk[*at + 0x5a..*at + 0x5c] != [0, 0];
    let places = (START..disk.len()).step_by(START).skip(1);
    places
        .filter(is_copy)
        .filter(|at| disk[at + 0x68..at + 0x78] == disk[START + 0x68..START + 0x78])
        .collect()
}

#[test]
fn a_copy_is_found() {
    let disks = disks();
    in_threads("ext4-copies", disks.len(), |i, judges| {
        let (args, megabytes) = &disks[i];
        let what = format!("{args:?}");
        let mut machine = Machine::on(&judges.empty(args, *megabytes));
        let changes = [
            "change",
            "time|1700000000",
            "folder|/f",
            "file|/f/a",
            "write|/f/a|0|300000|7",
            "commit",
        ];
        assert_eq!(run(&mut machine, &changes, &what), Ok(()), "{what}");
        let good = machine.data;
        let whole = walk(&good, &what);
        let again = ["change", "file|/b", "write|/b|0|9000|3", "commit"];

        // What a copy has too: the magic number, all sizes and counts, the
        // features, the UUID and the label.
        let known: [&[usize]; 6] = [
            &[MAGIC, MAGIC + 1],
            &[START, START + 1, START + 4, START + 5],
            &[START + 0x28, START + 0x58, START + 0x5c, START + 0x60],
            &[START + 0x68, START + 0x77],
            &[START + 0x78],
            &[START + 0xfe, START + 0x150, START + 0x174],
        ];
        for places in known {
            let disk = flipped(&good, places);
            let what = format!("{what}, damaged at {places:x?}");
            if has_checksums(&good) {
                same(&walk(&disk, &what), &whole, &what);
                let mut machine = Machine::on(&disk);
                assert_eq!(run(&mut machine, &["change"], &what), Ok(()), "{what}");
                assert!(machine.data == good, "{what}: not as it was");
                assert!(
                    matches!(machine.log[..], [Op::Write(2, _), Op::Flush]),
                    "{what}: more than the superblock was written"
                );
                assert_eq!(run(&mut machine, &again, &what), Ok(()), "{what}");
                judges.check(&machine.data, false, &what);
            }
        }

        // More than that: a sector of it, or what is free, too.
        let mut half = flipped(&good, &[MAGIC]);
        Arc::make_mut(&mut half)[START + SECTOR_SIZE..START + 2 * SECTOR_SIZE].fill(0xff);
        for (disk, what) in [
            (lost(&good), format!("{what}, lost what is free")),
            (half, format!("{what}, lost its second half")),
        ] {
            if args.iter().any(|arg| arg.contains("sparse_super2")) && what.ends_with("half") {
                // That says which two groups have copies.
                let (_, result) = read(&disk, &["walk", "0"], &what);
                assert_eq!(result, Err(NONE.into()), "{what}");
                continue;
            }
            same(&walk(&disk, &what), &whole, &what);
            let mut machine = Machine::on(&disk);
            assert_eq!(run(&mut machine, &["change"], &what), Err(LOST.into()), "{what}");
            assert!(machine.log.is_empty(), "{what}: it was written to");
            // e2fsck repairs it from the same copy, and then it can be
            // written to.
            let mut machine = Machine::on(&judges.repaired_from_copy(&disk, &good));
            same(&walk(&machine.data, &what), &whole, &what);
            assert_eq!(run(&mut machine, &again, &what), Ok(()), "{what}");
            judges.check(&machine.data, false, &what);
        }

        // With the first copies damaged too, others do, and with none left
        // there is nothing to find.
        let mut disk = lost(&good).to_vec();
        let copies = copies(&good);
        assert!(!copies.is_empty(), "{what}");
        for (i, at) in copies.iter().enumerate() {
            let what = format!("{what}, with {i} copies damaged");
            same(&walk(&Arc::new(disk.clone()), &what), &whole, &what);
            disk[at + 0x38] ^= 1;
        }
        let (_, result) = read(&Arc::new(disk), &["walk", "0"], &what);
        assert_eq!(result, Err(NONE.into()), "{what}");
    });
}

/// After a crash the journal has all of the superblock, if it has anything.
/// Until that is there again, another crash changes nothing.
#[test]
fn a_crash_and_a_damaged_superblock() {
    let mut kinds = kinds();
    // The others have one block group here, and so no copies.
    kinds.retain(|kind| kind.args.contains(&"1024"));
    in_threads("ext4-superblock-crash", 2 * kinds.len(), |seed, judges| {
        let kind = &kinds[seed % kinds.len()];
        let what = format!("{}, seed {seed}", kind.name);
        let empty = judges.empty(&kind.args, 32);
        let mut machine = Machine::on(&empty);
        let mut script = Script::new(7000 + seed as u64, kind);
        while script.states.len() < 4 {
            script.batch(8);
        }
        assert_eq!(run(&mut machine, &script.args(), &what), Ok(()), "{what}");
        let states: Vec<Vec<String>> = script.states.iter().map(|state| state.lines()).collect();
        let mut rng = Rng(seed as u64 + 1);
        let mut replayed = 0;
        for (disk, at) in crashes(&empty, &machine.log, &mut rng) {
            let what = format!("{what}: a crash after {at}");
            let disk = lost(&disk);
            let (_, result) = read(&disk, &["walk", "0"], &what);
            let mut opened = Machine::on(&disk);
            if run(&mut opened, &["change"], &what) == Err(LOST.into()) {
                assert!(opened.log.is_empty(), "{what}: it was written to");
                // Its journal can have changes, but no superblock, if what is
                // free stayed the same.
                if result != Err(NOT_YET.into()) {
                    assert!(states.contains(&walk(&disk, &what)), "{what}");
                }
                continue;
            }
            assert_eq!(result, Err(NOT_YET.into()), "{what}");
            judges.check(&opened.data, false, &what);
            let found = walk(&opened.data, &what);
            assert!(states.contains(&found), "{what}: {found:#?}");
            replayed += 1;
            if replayed % 3 != 0 {
                continue;
            }
            for (disk, at) in crashes(&disk, &opened.log, &mut rng) {
                let what = format!("{what}, and again after {at}");
                let mut again = Machine::on(&disk);
                assert_eq!(run(&mut again, &["change"], &what), Ok(()), "{what}");
                judges.check(&again.data, false, &what);
                same(&walk(&again.data, &what), &found, &what);
            }
        }
        assert!(replayed >= 3, "{what}: {replayed} journals had changes");
    });
}

/// Copies of an older file system stay on a disk that is wiped, or gets
/// another one.
#[test]
fn what_was_replaced_does_not_come_back() {
    let Some(judges) = judges("ext4-replaced") else {
        return;
    };
    let args = ["-q", "-F", "-t", "ext4", "-b", "1024"];
    let mut machine = Machine::on(&judges.empty(&args, 200));
    assert_eq!(
        run(&mut machine, &["change", "file|/old", "commit"], "old"),
        Ok(())
    );
    let old = machine.data;
    let has_copy_of_old = |disk: &[u8]| {
        copies(&old)
            .iter()
            .any(|&at| disk[at..at + START] == old[at..at + START])
    };
    let none = |disk: Vec<u8>, what: &str| {
        let disk = Arc::new(disk);
        assert!(has_copy_of_old(&disk), "{what}: there is nothing to find");
        for command in ["walk", "change"] {
            let mut machine = Machine::on(&disk);
            let args = if command == "walk" {
                vec!["walk", "0"]
            } else {
                vec!["change"]
            };
            assert_eq!(run(&mut machine, &args, what), Err(NONE.into()), "{what}");
            assert!(machine.log.is_empty(), "{what}");
        }
    };
    let changed = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut disk = old.to_vec();
        change(&mut disk);
        disk
    };
    none(
        changed(&|d| d[MAGIC..MAGIC + 2].fill(0)),
        "its magic number wiped",
    );
    none(changed(&|d| d[..1 << 20].fill(0)), "its first megabyte wiped");
    none(
        changed(&|d| d[START..2 * START].fill(0xa5)),
        "something else there",
    );

    // Another ext4, whose own superblock is damaged then.
    let path = judges.dir.join("new.img");
    let args = ["-q", "-F", "-t", "ext4", "-b", "4096"];
    let new = judges.format(&path, &args, old.to_vec());
    assert!(has_copy_of_old(&new));
    assert_eq!(walk(&lost(&new), "a new one"), Vec::<String>::new());
    let mut machine = Machine::on(&flipped(&new, &[MAGIC]));
    assert_eq!(run(&mut machine, &["change"], "a new one"), Ok(()));
    assert!(machine.data == new);

    let Some(([mkfs], _)) = tools("ext4-replaced", "dosfstools", ["mkfs.fat"]) else {
        return;
    };
    for bits in ["16", "32"] {
        fs::write(&path, &old[..]).unwrap();
        tool(Command::new(&mkfs).args(["-F", bits]).arg(&path), &[0]);
        none(fs::read(&path).unwrap(), "a FAT file system");
    }
}

/// A file can have anything in it, such as a copy that says what its writer
/// wants. None is looked for where a disk keeps files.
#[test]
fn a_file_is_not_taken_for_a_copy() {
    let Some(judges) = judges("ext4-forged") else {
        return;
    };
    let with = |rest: &[&'static str]| [&["-q", "-F", "-t", "ext4"], rest].concat();
    // Disks with no copy where others have one: these have one block group, and
    // the last has copies in two others.
    for (args, megabytes) in [
        (MKE2FS_ARGS.to_vec(), 64),
        (with(&["-b", "2048", "-O", "^metadata_csum"]), 30),
        (with(&["-b", "1024", "-O", "sparse_super2,^resize_inode"]), 64),
    ] {
        let what = format!("{args:?}");
        let mut disk = judges.empty(&args, megabytes).to_vec();
        let real = copies(&disk);
        // With its own copies damaged, all blocks that any other disk has
        // copies in get what looks like one.
        for at in &real {
            disk[at + 0x38] ^= 1;
        }
        let first = disk[START..2 * START].to_vec();
        let mut forged = 0;
        for shift in 0..6 {
            let (block, groups) = (START << shift, [1, 3, 5, 7, 9, 25, 27, 49]);
            for group in groups {
                let start = (usize::from(shift == 0) + group * (block * 8).min(65528)) * block;
                if start + START > disk.len() || real.contains(&start) {
                    continue;
                }
                let copy = &mut disk[start..start + START];
                copy.copy_from_slice(&first);
                copy[0x18] = shift as u8;
                copy[0x14] = u8::from(shift == 0);
                copy[0x20..0x24].copy_from_slice(&((block * 8).min(65528) as u32).to_le_bytes());
                copy[0x5a] = group as u8;
                // Copies in all groups, and no checksums.
                copy[0x5d] &= !2;
                copy[0x64] &= !1;
                copy[0x65] &= !4;
                let inodes = u32::from_le_bytes(copy[0x28..0x2c].try_into().unwrap());
                let blocks = megabytes * 1024 * 1024 / block;
                let count = (blocks - usize::from(shift == 0)).div_ceil((block * 8).min(65528)) as u32;
                copy[0x4..0x8].copy_from_slice(&(blocks as u32).to_le_bytes());
                copy[..4].copy_from_slice(&(inodes * count).to_le_bytes());
                forged += 1;
            }
        }
        assert!(forged > 0, "{what}");
        for command in [&["walk", "0"][..], &["change"]] {
            let mut machine = Machine::on(&lost(&Arc::new(disk.clone())));
            let result = run(&mut machine, command, &what);
            assert_eq!(result, Err(NONE.into()), "{what}: {command:?}");
            assert!(machine.log.is_empty(), "{what}");
        }
    }
}
