//! `lib/fat`, the FAT library written in Squire, on disks made by dosfstools
//! and mtools, and by itself. It has to find everything that was put on them
//! (`read`), and what it writes has to pass `fsck.fat` and be found by
//! mtools, whenever it is cut short (`write`).

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/machine.rs"]
mod machine;
mod read;
mod write;

use common::{tools, write_sparse};
use machine::{Machine, Op, Rng, damage, read, run, tool};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

/// The app that uses the library.
const PROGRAM: &str = "tests/fat/program";

/// dosfstools and mtools, and a folder for a test's files.
struct Tools {
    mkfs: PathBuf,
    fsck: PathBuf,
    mcopy: PathBuf,
    mattrib: PathBuf,
    mformat: PathBuf,
    dir: PathBuf,
}

fn fat_tools(test: &str) -> Option<Tools> {
    let names = ["mkfs.fat", "fsck.fat", "mcopy", "mattrib", "mformat"];
    let ([mkfs, fsck, mcopy, mattrib, mformat], dir) = tools(test, "dosfstools and mtools", names)?;
    Some(Tools {
        mkfs,
        fsck,
        mcopy,
        mattrib,
        mformat,
        dir,
    })
}

/// A kind of disk: its size, and how `mkfs.fat` makes it.
struct Kind {
    name: &'static str,
    kib: usize,
    args: &'static [&'static str],
}

const FAT12: Kind = Kind {
    name: "FAT12",
    kib: 7 << 10,
    args: &["-F", "12", "-s", "4"],
};
const FAT16: Kind = Kind {
    name: "FAT16",
    kib: 24 << 10,
    args: &["-F", "16", "-s", "2", "-r", "2048"],
};
const FAT32: Kind = Kind {
    name: "FAT32",
    kib: 36 << 10,
    args: &["-F", "32", "-s", "1"],
};
const KINDS: [Kind; 6] = [
    FAT12,
    FAT16,
    FAT32,
    Kind {
        name: "FAT32 with few clusters, one table",
        kib: 20 << 10,
        args: &["-F", "32", "-s", "8", "-f", "1"],
    },
    Kind {
        name: "FAT16 with sectors of 2 KiB",
        kib: 24 << 10,
        args: &["-F", "16", "-S", "2048", "-s", "1"],
    },
    Kind {
        name: "FAT32 with sectors of 4 KiB, large clusters",
        kib: 40 << 10,
        args: &["-F", "32", "-S", "4096", "-s", "8"],
    },
];

impl Tools {
    /// An empty disk. What `mkfs.fat` does not write is not zeros, so that
    /// reading any of it shows.
    fn disk(&self, kind: &Kind) -> PathBuf {
        let path = self.dir.join("disk.img");
        fs::write(&path, vec![0xa5u8; kind.kib << 10]).unwrap();
        tool(
            Command::new(&self.mkfs)
                .args(kind.args)
                .args(["-n", "SQUIRE FAT"])
                .arg(&path),
            &[0],
        );
        path
    }

    /// One of mtools, on `disk`.
    fn mtool(&self, name: &Path, disk: &Path) -> Command {
        let mut command = Command::new(name);
        command
            // Disks do not say in which time zone their times are.
            .env("TZ", "UTC")
            .env("MTOOLS_SKIP_CHECK", "1")
            .env("MTOOLSRC", "/dev/null")
            // Names go through the locale's characters.
            .env("LC_ALL", "C.UTF-8")
            .arg("-i")
            .arg(disk);
        command
    }

    /// How `fsck.fat` with `flag` exits, and what it says, on `disk`: a copy
    /// of it in the file `check.img`.
    fn fsck(&self, disk: &[u8], flag: &str) -> (i32, String) {
        let path = self.dir.join("check.img");
        write_sparse(&path, disk);
        let out = Command::new(&self.fsck).arg(flag).arg(&path).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        (out.status.code().unwrap(), said.into_owned())
    }

    /// `disk` after `fsck.fat -a` repaired it.
    fn repaired(&self, disk: &[u8], what: &str) -> Vec<u8> {
        let (code, said) = self.fsck(disk, "-a");
        assert!(code <= 1, "{what}: {said}");
        fs::read(self.dir.join("check.img")).unwrap()
    }

    /// How many bytes are free on `disk`, by `fsck.fat`'s count.
    fn free(&self, disk: &[u8], what: &str) -> u64 {
        let (_, said) = self.fsck(disk, "-n");
        // "check.img: 12 files, 345/6789 clusters"
        let mut lines = said.lines().filter_map(|line| line.strip_suffix(" clusters"));
        let counts = lines
            .next()
            .and_then(|line| line.rsplit(' ').next()?.split_once('/'));
        let (used, all) = counts.unwrap_or_else(|| panic!("{what}: {said}"));
        let number = |text: &str| text.parse::<u64>().unwrap();
        let sector = u16::from_le_bytes([disk[11], disk[12]]);
        (number(all) - number(used)) * u64::from(sector) * u64::from(disk[13])
    }

    /// Fail unless `fsck.fat` finds nothing wrong with `disk`.
    fn check(&self, disk: &[u8], what: &str) {
        let (code, said) = self.fsck(disk, "-n");
        assert_eq!(code, 0, "{what}: fsck.fat found problems:\n{said}");
    }
}

/// All of what is on `disk`, a line each, sorted.
fn walk(disk: &Arc<Vec<u8>>, what: &str) -> Vec<String> {
    let (mut lines, result) = read(disk, &["walk", "1000000000"], what);
    assert_eq!(result, Ok(()), "{what}");
    lines.sort();
    lines
}
