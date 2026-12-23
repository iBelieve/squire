//! What the library reads: it has to find everything that was put on a disk,
//! refuse disks it cannot read, and give errors, never trap, on damaged
//! ones.

use crate::common::{bytes, sum};
use crate::{FAT16, FAT32, KINDS, Kind, Machine, Rng, Tools, damage, fat_tools, read, run, tool, walk};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

/// Files of every kind the library reads, in the folder `dir`.
fn make_tree(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir.join("a folder/b/C")).unwrap();
    fs::write(dir.join("empty"), b"").unwrap();
    fs::write(dir.join("small.txt"), b"hello, FAT\n").unwrap();
    fs::write(dir.join("UPPER.TXT"), b"HELLO").unwrap();
    fs::write(dir.join("Mixed.Txt"), b"Hello").unwrap();
    fs::write(dir.join("a folder/b/C/big.bin"), bytes(3 << 20, 5)).unwrap();
    fs::write(dir.join("a folder/odd size.bin"), bytes(100_001, 9)).unwrap();
    fs::write(dir.join("a folder/naïve ☃.txt"), "snow").unwrap();
    fs::write(dir.join("x".repeat(250)), b"a long name").unwrap();
    fs::write(dir.join("thirteen char"), b"13").unwrap();
    // A folder of many clusters.
    fs::create_dir(dir.join("many")).unwrap();
    for i in 0..600 {
        fs::write(dir.join(format!("many/a file, number {i}")), format!("{i}")).unwrap();
    }
    let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let file = fs::File::options().write(true).open(dir.join("small.txt"));
    file.unwrap().set_modified(old).unwrap();
}

impl Tools {
    /// Put all of `tree` on `disk`, with its times.
    fn fill(&self, disk: &Path, tree: &Path) {
        for entry in fs::read_dir(tree).unwrap() {
            let mut copy = self.mtool(&self.mcopy, disk);
            tool(
                copy.args(["-s", "-m", "-Q"])
                    .arg(entry.unwrap().path())
                    .arg("::/"),
                &[0],
            );
        }
    }

    pub fn full_disk(&self, kind: &Kind) -> Vec<u8> {
        let tree = self.dir.join("tree");
        make_tree(&tree);
        let path = self.disk(kind);
        self.fill(&path, &tree);
        fs::read(&path).unwrap()
    }
}

/// The lines the program should print for what is in `dir`, at `path`,
/// without their times.
fn expected(dir: &Path, path: &str, lines: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{path}/{}", entry.file_name().to_str().unwrap());
        if entry.path().is_dir() {
            lines.push(format!("{name} Folder"));
            expected(&entry.path(), &name, lines);
        } else {
            let data = fs::read(entry.path()).unwrap();
            let modified = entry.metadata().unwrap().modified().unwrap();
            let seconds = modified.duration_since(UNIX_EPOCH).unwrap().as_secs() / 2 * 2;
            let marks = if name == "/small.txt" { "rh" } else { "" };
            lines.push(format!(
                "{name} File {seconds} {marks} {} {:016x}",
                data.len(),
                sum(&data)
            ));
        }
    }
}

/// Folders' times are those of the copying.
fn without_folder_times(line: &str) -> String {
    match line.split_once(" Folder ") {
        Some((name, _)) => format!("{name} Folder"),
        None => line.to_string(),
    }
}

#[test]
fn it_reads_what_mtools_writes() {
    let Some(tools) = fat_tools("fat-read") else {
        return;
    };
    let tree = tools.dir.join("tree");
    make_tree(&tree);
    let mut wanted = Vec::new();
    expected(&tree, "", &mut wanted);
    wanted.sort();
    // As tools/make-pi-card.sh makes them.
    let path = tools.dir.join("mformat.img");
    fs::write(&path, vec![0; 64 << 20]).unwrap();
    let mut format = tools.mtool(&tools.mformat, &path);
    let geometry = ["-F", "-c", "8", "-T", "131072", "-h", "255", "-s", "63"];
    tool(format.args(geometry).args(["-v", "SQUIRE FAT", "::"]), &[0]);

    for kind in KINDS.iter().map(Some).chain([None]) {
        let what = kind.map_or("mformat's", |kind| kind.name);
        let path = kind.map_or(path.clone(), |kind| tools.disk(kind));
        tools.fill(&path, &tree);
        let mut mark = tools.mtool(&tools.mattrib, &path);
        tool(mark.args(["+r", "+h", "::/small.txt"]), &[0]);
        let disk = Arc::new(fs::read(&path).unwrap());
        tools.check(&disk, what);

        let mut found: Vec<_> = walk(&disk, what)
            .iter()
            .map(|l| without_folder_times(l))
            .collect();
        found.sort();
        for (found, wanted) in found.iter().zip(&wanted) {
            assert_eq!(found, wanted, "{what}");
        }
        assert_eq!(found.len(), wanted.len(), "{what}");
        let label = read(&disk, &["label"], what);
        assert_eq!(label, (vec!["SQUIRE FAT".into()], Ok(())), "{what}");

        // Parts of files, by path.
        for (file, start, count) in [
            ("a folder/b/C/big.bin", 0, 1),
            ("a folder/b/C/big.bin", 4095, 4098),
            ("a folder/b/C/big.bin", 1_234_567, 1_000_000),
            // The most at a time, from inside a cluster.
            ("a folder/b/C/big.bin", 1, 1 << 20),
            ("a folder/odd size.bin", 99_999, 1000),
            ("small.txt", 5, 0),
            ("small.txt", 500, 10),
            ("empty", 0, 10),
        ] {
            let data = fs::read(tree.join(file)).unwrap();
            let part = &data[start.min(data.len())..(start + count).min(data.len())];
            let line = format!("{} {:016x}", part.len(), sum(part));
            // The case of a name does not matter, and its short one does too.
            for path in [
                file.to_string(),
                file.to_uppercase(),
                file.replace("a folder", "AFOLDE~1"),
            ] {
                let args = ["read", &start.to_string(), &count.to_string(), &path];
                assert_eq!(
                    read(&disk, &args, what),
                    (vec![line.clone()], Ok(())),
                    "{what}: {args:?}"
                );
            }
        }
        for missing in ["no", "a folder/no", "small.txt/x"] {
            let (_, result) = read(&disk, &["read", "0", "1", missing], what);
            assert_eq!(result, Err(format!("no {missing}")), "{what}");
        }
    }
}

/// Disks it cannot read, and why it says so.
#[test]
fn it_refuses_what_it_cannot_read() {
    let Some(tools) = fat_tools("fat-refuse") else {
        return;
    };
    let good = fs::read(tools.disk(&FAT32)).unwrap();
    let refuse = |why: &str, change: &dyn Fn(&mut Vec<u8>)| {
        let mut disk = good.clone();
        change(&mut disk);
        let (_, result) = read(&Arc::new(disk), &["walk", "0"], why);
        assert_eq!(result, Err(why.to_string()));
    };
    refuse("the disk is empty", &|d| d.clear());
    refuse("the disk has no FAT file system", &|d| d.fill(0));
    refuse("the file system is exFAT, which cannot be read yet", &|d| {
        d[3..11].copy_from_slice(b"EXFAT   ")
    });
    refuse("the file system is larger than its disk", &|d| {
        d.truncate(1 << 20)
    });
    refuse("the file system is of a FAT32 version this does not know", &|d| {
        d[42] = 1
    });
    refuse("the file system's first sector is damaged", &|d| d[13] = 3);
    refuse(
        "the file system is damaged: a file's clusters make no sense",
        &|d| {
            // The root's cluster is free.
            d[32 * 512 + 8..32 * 512 + 12].fill(0)
        },
    );
    refuse("the file system is damaged: a folder has no end", &|d| {
        d[32 * 512 + 8..32 * 512 + 12].copy_from_slice(&[2, 0, 0, 0])
    });
}

/// Damaged disks: with bytes changed in what the library reads to find the
/// files, it gives errors or wrong files, but never traps, reads outside the
/// disk or runs on without end. Nor do changes.
#[test]
fn damaged_disks_do_not_stop_it() {
    let Some(tools) = fat_tools("fat-damage") else {
        return;
    };
    for kind in [FAT16, FAT32] {
        let good = tools.full_disk(&kind);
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
                        // The first sector matters more than any other.
                        let sectors = if seed % 4 == 0 { &sectors[..1] } else { sectors };
                        damage(&mut disk, sectors, &mut rng);
                        if seed % 4 == 0 {
                            disk[510..512].copy_from_slice(&[0x55, 0xaa]);
                        }
                        let what = format!("damage {seed}");
                        let disk = Arc::new(disk);
                        // It may fail, as long as it does not trap.
                        let (lines, result) = read(&disk, &["walk", "100000"], &what);
                        if result.is_err() || lines.iter().any(|l| l.contains(" error: ")) {
                            noticed.fetch_add(1, Ordering::Relaxed);
                        }
                        for change in [
                            "save|/small.txt|5000|1",
                            "save|/many/a new one|5000|1",
                            "folder|/a folder/new",
                            "remove|/a folder/b/C/big.bin",
                            "rename|/a folder/b|/many/moved",
                        ] {
                            let mut machine = Machine::on(&disk);
                            let _ = run(&mut machine, &["change", change], &what);
                        }
                    }
                });
            }
        });
        let noticed = noticed.into_inner();
        assert!(
            noticed > RUNS / 8,
            "the damage was hardly noticed: {noticed} of {RUNS}"
        );
    }
}

/// How many damaged disks to read, of each kind.
const RUNS: usize = 200;
