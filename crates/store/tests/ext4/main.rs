//! `lib/ext4`, the ext4 library written in Squire, on disks made by
//! e2fsprogs, by this crate's store and by itself. It has to find
//! everything that was put on them (`read`), and what it writes has to pass
//! `e2fsck`, whenever it is cut short (`write`). It takes turns with Linux's
//! own driver, too (`linux`).
//!
//! `program`, a Squire app compiled here, uses the library: it prints what
//! it finds, and makes the changes it is told to. Needs e2fsprogs, as
//! `judges.rs` does.

#[path = "../common/mod.rs"]
mod common;
mod index;
mod journal;
#[cfg(target_os = "linux")]
mod linux;
#[path = "../common/machine.rs"]
mod machine;
mod read;
mod superblock;
mod write;

use common::{DISK_MIB, Judges};
use machine::{Machine, Op, Rng, damage, read, run, tool};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

/// The app that uses the library.
const PROGRAM: &str = "tests/ext4/program";

/// All of what is on `disk`, a line each, sorted; `lost+found` left out,
/// which mke2fs makes.
fn walk(disk: &Arc<Vec<u8>>, what: &str) -> Vec<String> {
    let (mut lines, result) = read(disk, &["walk", "1000000000"], what);
    assert_eq!(result, Ok(()), "{what}");
    lines.retain(|line| !line.starts_with("/lost+found "));
    lines.sort();
    lines
}

impl Judges {
    /// A disk that `mke2fs` with `args` makes of `tree`. What it does
    /// not write is not zeros, so that reading any of it shows.
    fn disk_of(&self, tree: &Path, args: &[&str]) -> std::path::PathBuf {
        let path = self.dir.join("disk.img");
        fs::write(&path, vec![0xa5u8; DISK_MIB << 20]).unwrap();
        tool(
            Command::new(&self.mke2fs)
                .args(args)
                .args(["-E", "nodiscard,lazy_itable_init=0,lazy_journal_init=0"])
                .arg("-d")
                .arg(tree)
                .arg(&path),
            &[0],
        );
        path
    }
}
