//! `lib/ext4`, the ext4 library written in Squire, on disks made by
//! e2fsprogs, by this crate's store and by itself. It has to find
//! everything that was put on them (`read`), and what it writes has to pass
//! `e2fsck`, whenever it is cut short (`write`).
//!
//! `program`, a Squire app compiled here, uses the library: it prints what
//! it finds, and makes the changes it is told to. Needs e2fsprogs, as
//! `judges.rs` does.

#[path = "../common/mod.rs"]
mod common;
mod read;
mod write;

use common::machine::{Machine, Program};
use common::rng::Rng;
use common::{DISK_MIB, Judges};
use squire_store::SECTOR_SIZE;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, OnceLock};

/// Run the program on `machine` with `args`: gives the error it ends with,
/// if any. Fails if it traps.
fn run(machine: &mut Machine, args: &[&str], what: &str) -> Result<(), String> {
    static PROGRAM: OnceLock<Program> = OnceLock::new();
    PROGRAM
        .get_or_init(|| Program::load("tests/ext4/program"))
        .run(machine, args, what)
}

/// What the program prints with `args`, which only read `disk`, and the
/// error it ends with.
fn read(disk: &Arc<Vec<u8>>, args: &[&str], what: &str) -> (Vec<String>, Result<(), String>) {
    let mut machine = Machine::on(disk);
    let result = run(&mut machine, args, what);
    (machine.printed(), result)
}

/// All of what is on `disk`, a line each, sorted; `lost+found` left out,
/// which mke2fs makes.
fn walk(disk: &Arc<Vec<u8>>, what: &str) -> Vec<String> {
    let (mut lines, result) = read(disk, &["walk", "1000000000"], what);
    assert_eq!(result, Ok(()), "{what}");
    lines.retain(|line| !line.starts_with("/lost+found "));
    lines.sort();
    lines
}

/// Run a tool of e2fsprogs, which should exit with one of `codes`.
fn tool(command: &mut Command, codes: &[i32]) {
    let out = command.output().unwrap();
    assert!(
        out.status.code().is_some_and(|c| codes.contains(&c)),
        "{command:?}:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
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

/// Change up to 20 bytes of `disk`, in some of `sectors`.
fn damage(disk: &mut [u8], sectors: &[u64], rng: &mut Rng) {
    for _ in 0..1 + rng.below(20) {
        // Bytes that are not zero matter more often.
        for _ in 0..50 {
            let sector = sectors[rng.below(sectors.len())] as usize;
            let at = sector * SECTOR_SIZE + rng.below(SECTOR_SIZE);
            if disk[at] != 0 || rng.below(50) == 0 {
                disk[at] = [0, 1, 0x7f, 0xff, rng.below(256) as u8][rng.below(5)];
                break;
            }
        }
    }
}
