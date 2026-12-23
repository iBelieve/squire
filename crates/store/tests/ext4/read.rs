//! What the library reads: it has to find everything that was put on a disk,
//! refuse disks it cannot read, and give errors, never trap, on damaged
//! ones.

use crate::common::{DISK_MIB, bytes, judges, sum};
use crate::{Machine, Rng, damage, read, run, tool, walk};
use squire_store::{MKE2FS_ARGS, SECTOR_SIZE};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

/// Files of every kind the library reads, in the folder `dir`.
pub fn make_tree(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("a/b/c")).unwrap();
    fs::write(dir.join("empty"), b"").unwrap();
    fs::write(dir.join("small.txt"), b"hello, ext4\n").unwrap();
    fs::write(dir.join("a/b/c/big.bin"), bytes(3 << 20, 5)).unwrap();
    fs::write(dir.join("a/odd size.bin"), bytes(100_001, 9)).unwrap();
    fs::write(dir.join("a/naïve ☃.txt"), "snow").unwrap();
    fs::write(dir.join("x".repeat(255)), b"a long name").unwrap();
    fs::hard_link(dir.join("small.txt"), dir.join("a/same.txt")).unwrap();
    fs::set_permissions(dir.join("small.txt"), fs::Permissions::from_mode(0o4751)).unwrap();
    let old = UNIX_EPOCH + Duration::from_secs(86_400);
    let file = fs::File::options()
        .write(true)
        .open(dir.join("small.txt"))
        .unwrap();
    file.set_modified(old).unwrap();

    // Links: the longest target that fits in the inode, and one too long.
    symlink("small.txt", dir.join("link")).unwrap();
    symlink("/".repeat(59), dir.join("link-59")).unwrap();
    symlink("y".repeat(60), dir.join("link-60")).unwrap();
    symlink("z/".repeat(400), dir.join("a/link-800")).unwrap();

    // More extents than fit in one node, or in one level of nodes with
    // blocks of 1 KiB, and holes before, between and after them.
    let mut holes = fs::File::create(dir.join("holes.bin")).unwrap();
    for i in 0..700u64 {
        holes.seek(SeekFrom::Start(4096 + i * 8192)).unwrap();
        holes.write_all(&bytes(4096, i as u8 | 1)).unwrap();
    }
    holes.set_len(700 * 8192 + 1_000_000).unwrap();
    let mut set_aside = fs::File::create(dir.join("set-aside.bin")).unwrap();
    set_aside.write_all(&bytes(4096, 1)).unwrap();
    set_aside.set_len(1 << 20).unwrap();

    // A folder of many blocks: its index has two levels with blocks of 1 KiB.
    fs::create_dir(dir.join("many")).unwrap();
    for i in 0..5000 {
        // Most have nothing in them, so that they fit on the disk.
        let data = if i < 1000 { format!("{i}") } else { String::new() };
        fs::write(dir.join(format!("many/a file, number {i}")), data).unwrap();
    }
}

/// The lines the reader should print for what is in `dir`, at `path`.
pub fn expected(dir: &Path, path: &str, attributes: &dyn Fn(&str) -> String, lines: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{path}/{}", entry.file_name().to_str().unwrap());
        let meta = fs::symlink_metadata(entry.path()).unwrap();
        let (kind, links, about) = if meta.is_dir() {
            let folders = fs::read_dir(entry.path())
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
                .count() as u64;
            expected(&entry.path(), &name, attributes, lines);
            // Not every file system counts a folder's links as ext4 does.
            ("Folder", 2 + folders, String::new())
        } else if meta.is_symlink() {
            let target = fs::read_link(entry.path()).unwrap();
            ("Link", meta.nlink(), format!("-> {}", target.display()))
        } else if !meta.is_file() {
            ("Special", meta.nlink(), String::new())
        } else {
            let data = fs::read(entry.path()).unwrap();
            (
                "File",
                meta.nlink(),
                format!("{} {:016x}", data.len(), sum(&data)),
            )
        };
        lines.push(format!(
            "{name} {kind} {} {}:{} {links} {}{} {about}",
            meta.mode() & 0o7777,
            meta.uid(),
            meta.gid(),
            meta.mtime(),
            attributes(&name),
        ));
    }
}

/// Every file on disks made by e2fsprogs, with the options Squire's own
/// disks have, with mke2fs's defaults, and with others.
#[test]
fn it_reads_what_e2fsprogs_writes() {
    let Some(judges) = judges("ext4-read") else { return };
    let tree = judges.dir.join("tree");
    make_tree(&tree);
    let long = "long value ".repeat(70);
    fs::write(judges.dir.join("long"), &long).unwrap();
    let hex = |s: &str| s.bytes().map(|b| format!("{b:02x}")).collect::<String>();
    let attributes = |name: &str| match name {
        "/small.txt" | "/a/same.txt" => {
            format!(" user.kind={} user.long={}", hex("short"), hex(&long))
        }
        "/a" => format!(" trusted.zone={}", hex("user")),
        _ => String::new(),
    };
    let mut wanted = Vec::new();
    expected(&tree, "", &attributes, &mut wanted);
    wanted.sort();

    let default = ["-q", "-F", "-t", "ext4"];
    let with = |more: &[&'static str]| [&default[..], more].concat();
    for (what, args) in [
        ("Squire's options", MKE2FS_ARGS.to_vec()),
        ("the default options", with(&[])),
        ("1 KiB blocks", with(&["-b", "1024"])),
        (
            "small inodes, no groups",
            with(&["-b", "2048", "-I", "128", "-O", "^64bit,^metadata_csum,^flex_bg"]),
        ),
        (
            "16 KiB blocks",
            with(&["-b", "16384", "-N", "8000", "-O", "^has_journal"]),
        ),
    ] {
        let path = judges.disk_of(&tree, &args);
        judges.debugfs(&path, "ea_set /small.txt user.kind short");
        let long = judges.dir.join("long");
        judges.debugfs(
            &path,
            &format!("ea_set -f {} /small.txt user.long", long.display()),
        );
        judges.debugfs(&path, "ea_set /a trusted.zone user");
        judges.debugfs(&path, "fallocate /set-aside.bin 5 20");
        // This gives large folders an index, where the disk has them. It
        // may exit with 1: it changed the disk.
        tool(Command::new(&judges.e2fsck).arg("-fyD").arg(&path), &[0, 1]);
        let disk = Arc::new(fs::read(&path).unwrap());
        judges.check(&disk, false, what);

        let found = walk(&disk, what);
        for (found, wanted) in found.iter().zip(&wanted) {
            assert_eq!(found, wanted, "{what}");
        }
        assert_eq!(found.len(), wanted.len(), "{what}");

        // Parts of files, by path.
        for (file, start, count) in [
            ("a/b/c/big.bin", 0, 1),
            ("a/b/c/big.bin", 4095, 4098),
            ("a/b/c/big.bin", 1_234_567, 1_000_000),
            // The most at a time, from inside a block.
            ("a/b/c/big.bin", 1, 1 << 20),
            ("a/odd size.bin", 99_999, 1000),
            ("holes.bin", 4000, 100),
            ("holes.bin", 5_555_555, 1 << 20),
            ("small.txt", 5, 0),
            ("small.txt", 500, 10),
        ] {
            let data = fs::read(tree.join(file)).unwrap();
            let part = &data[start.min(data.len())..(start + count).min(data.len())];
            let args = ["read", &start.to_string(), &count.to_string(), file];
            let line = format!("{} {:016x}", part.len(), sum(part));
            assert_eq!(read(&disk, &args, what), (vec![line], Ok(())), "{what}: {args:?}");
        }
        for missing in ["no", "a/no", "small.txt/x", "link/x"] {
            let (_, result) = read(&disk, &["read", "0", "1", missing], what);
            assert_eq!(result, Err(format!("no {missing}")), "{what}");
        }
    }
}

/// Times after 2038 take bits outside the first 128 bytes of an inode.
#[test]
fn it_reads_times_past_2038() {
    let Some(judges) = judges("ext4-time") else { return };
    let tree = judges.dir.join("tree");
    let _ = fs::remove_dir_all(&tree);
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("later"), "").unwrap();
    let path = judges.disk_of(&tree, &MKE2FS_ARGS);
    judges.debugfs(&path, "set_inode_field /later mtime 0x2a05f200");
    judges.debugfs(&path, "set_inode_field /later mtime_extra 0xffffff01");
    let lines = walk(&Arc::new(fs::read(&path).unwrap()), "times");
    assert!(lines[0].contains(" 5000000000 "), "{lines:?}");
}

/// Disks it cannot read, and why it says so.
#[test]
fn it_refuses_what_it_cannot_read() {
    let Some(judges) = judges("ext4-refuse") else {
        return;
    };
    // Checksums would notice the changes first.
    let plain = [&MKE2FS_ARGS[..], &["-O", "^metadata_csum"]].concat();
    let good = judges.empty(&plain, DISK_MIB).to_vec();
    let refuse = |why: &str, change: &dyn Fn(&mut Vec<u8>)| {
        let mut disk = good.clone();
        change(&mut disk);
        let (_, result) = read(&Arc::new(disk), &["walk", "0"], why);
        assert_eq!(result, Err(why.to_string()));
    };
    refuse("the disk is too small to have a file system", &|d| {
        d.truncate(1024)
    });
    refuse("the disk has no ext4 file system", &|d| d.fill(0));
    refuse("the file system is larger than its disk", &|d| {
        d.truncate(32 << 20)
    });
    refuse(
        "the file system has changes in its journal that are not replayed, encryption, which cannot be read yet",
        &|d| {
            d[1024 + 0x60] |= 0x4;
            d[1024 + 0x62] |= 0x1;
        },
    );
    refuse("the file system has unknown features (80000000)", &|d| {
        d[1024 + 0x63] |= 0x80
    });
    refuse(
        "the file system is older than ext4: its files have no extents, or its folders no types",
        &|d| d[1024 + 0x60] &= !0x40,
    );
    refuse("the file system's superblock is damaged", &|d| {
        d[1024 + 0x28] ^= 1
    });
}

/// Numbers so large that sums of them would overflow, or loops over them
/// never end.
#[test]
fn it_gives_errors_for_impossible_sizes() {
    let Some(judges) = judges("ext4-sizes") else {
        return;
    };
    let tree = judges.dir.join("tree");
    let _ = fs::remove_dir_all(&tree);
    fs::create_dir(&tree).unwrap();
    // With 64-byte group descriptors, but no checksums: they would
    // notice first.
    let args = ["-q", "-F", "-t", "ext4", "-b", "4096", "-O", "^metadata_csum"];
    let path = judges.disk_of(&tree, &args);
    let good = fs::read(&path).unwrap();
    let number = |at: usize| u32::from_le_bytes(good[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(good[1024 + 0xfe], 64, "the size of a descriptor");
    let table = number(4096 + 0x8) * 4096;
    let inode_size = number(1024 + 0x58) & 0xffff;
    let refuse = |why: &str, at: usize, bytes: &[u8]| {
        let mut disk = good.clone();
        disk[at..at + bytes.len()].copy_from_slice(bytes);
        let (_, result) = read(&Arc::new(disk), &["read", "0", "1", "no"], why);
        assert_eq!(result, Err(why.to_string()));
    };
    let larger = "the file system is larger than its disk";
    refuse(larger, 1024 + 0x150, &[0xff, 0xff, 0xff, 0x7f]);
    let outside = "the file system is damaged: a block group's inodes are not on the disk";
    refuse(outside, 4096 + 0x28, &[0xff, 0xff, 0xff, 0x7f]);
    refuse(outside, 4096 + 0x28, &[0xff, 0xff, 0xff, 0xff]);
    // The root folder's inode is the second. One more block than extents
    // can count, and as many: 2^32, nearly all a hole.
    let size_high = table + inode_size + 0x6c;
    refuse(
        "the file system is damaged: inode 2 makes no sense",
        size_high,
        &[1, 0x10],
    );
    refuse("no no", size_high, &[0xff, 0x0f]);
}

/// Damaged disks: with bytes changed in what the library reads to find the
/// files, it gives errors or wrong files, but never traps, reads outside the
/// disk or runs on without end.
#[test]
fn damaged_disks_do_not_stop_it() {
    let Some(judges) = judges("ext4-damage") else {
        return;
    };
    let tree = judges.dir.join("tree");
    make_tree(&tree);
    fs::remove_dir_all(tree.join("many")).unwrap();
    for args in [
        MKE2FS_ARGS.to_vec(),
        vec![
            "-q",
            "-F",
            "-t",
            "ext4",
            "-b",
            "1024",
            "-O",
            "^has_journal,^metadata_csum",
        ],
    ] {
        let path = judges.disk_of(&tree, &args);
        judges.debugfs(&path, "ea_set /small.txt user.kind short");
        let good = fs::read(&path).unwrap();
        // With none of the files' contents, it reads only structures.
        let mut machine = Machine::on(&Arc::new(good.clone()));
        assert_eq!(run(&mut machine, &["walk", "0"], "undamaged"), Ok(()));
        let sectors: Vec<u64> = machine.reads.into_iter().collect();

        // How many disks it noticed something on.
        let noticed = AtomicUsize::new(0);
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        std::thread::scope(|scope| {
            for t in 0..threads {
                let (good, sectors, noticed) = (&good, &sectors, &noticed);
                scope.spawn(move || {
                    for seed in (t..RUNS).step_by(threads) {
                        let mut disk = good.clone();
                        let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed as u64 + 1));
                        damage(&mut disk, sectors, &mut rng);
                        let what = format!("damage {seed}");
                        // It may fail, as long as it does not trap.
                        let (lines, result) = read(&Arc::new(disk), &["walk", "0"], &what);
                        if result.is_err() || lines.iter().any(|l| l.contains(" error: ")) {
                            noticed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        let noticed = noticed.into_inner();
        assert!(
            noticed > RUNS / 4,
            "the damage was hardly noticed: {noticed} of {RUNS}"
        );
    }
}

/// With checksums, any damage is noticed, unless nothing is wrong with what
/// was read.
#[test]
fn checksums_notice_damage() {
    let Some(judges) = judges("ext4-checksums") else {
        return;
    };
    let tree = judges.dir.join("tree");
    make_tree(&tree);
    // Where these lead is in blocks like a file's, which have no checksums.
    for link in ["link-60", "a/link-800"] {
        fs::remove_file(tree.join(link)).unwrap();
    }
    // Enough for an index.
    for i in 1000..5000 {
        fs::remove_file(tree.join(format!("many/a file, number {i}"))).unwrap();
    }
    let path = judges.disk_of(&tree, &["-q", "-F", "-t", "ext4", "-b", "1024"]);
    let long = judges.dir.join("long");
    fs::write(&long, "x".repeat(700)).unwrap();
    judges.debugfs(
        &path,
        &format!("ea_set -f {} /small.txt user.long", long.display()),
    );
    tool(Command::new(&judges.e2fsck).arg("-fyD").arg(&path), &[0, 1]);
    let good = fs::read(&path).unwrap();
    let mut machine = Machine::on(&Arc::new(good.clone()));
    let read_all = ["walk", "0"];
    assert_eq!(run(&mut machine, &read_all, "undamaged"), Ok(()));
    let whole = machine.printed();
    let sectors: Vec<u64> = machine.reads.into_iter().collect();

    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let noticed = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for t in 0..threads {
            let (good, sectors, noticed, whole) = (&good, &sectors, &noticed, &whole);
            scope.spawn(move || {
                for seed in (t..RUNS).step_by(threads) {
                    // One bit.
                    let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed as u64 + 1));
                    let mut disk = good.clone();
                    let at =
                        sectors[rng.below(sectors.len())] as usize * SECTOR_SIZE + rng.below(SECTOR_SIZE);
                    disk[at] ^= 1 << rng.below(8);
                    let what = format!("a bit of byte {at} changed");
                    let (lines, result) = read(&Arc::new(disk), &read_all, &what);
                    if result.is_err() || lines.iter().any(|l| l.contains(" error: ")) {
                        noticed.fetch_add(1, Ordering::Relaxed);
                    } else {
                        assert_eq!(&lines, whole, "{what}, and nothing was said");
                    }
                }
            });
        }
    });
    let noticed = noticed.into_inner();
    assert!(
        noticed > RUNS / 4,
        "the damage was hardly noticed: {noticed} of {RUNS}"
    );
}

/// How many damaged disks to read, of each kind.
const RUNS: usize = 300;
