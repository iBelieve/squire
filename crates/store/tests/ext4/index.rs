//! Folders with an index of their names: the library and e2fsprogs have to
//! find each other's right, for every kind of hash. (`linux.rs` has Linux's
//! own driver do the same.)

use crate::common::{Judges, write_sparse};
use crate::machine::crashes;
use crate::write::{in_threads, same};
use crate::{Machine, Rng, damage, read, run, tool, walk};
use std::fs;
use std::process::Command;
use std::sync::Arc;

/// The options of `mke2fs` for the disks here, with checksums and without:
/// small blocks fill sooner.
const OPTIONS: [[&str; 8]; 2] = [
    ["-q", "-F", "-t", "ext4", "-b", "1024", "-O", "metadata_csum"],
    ["-q", "-F", "-t", "ext4", "-b", "1024", "-O", "^metadata_csum"],
];

/// Names that hashes find hard: with bytes above 127, and of all lengths.
pub fn name(i: usize) -> String {
    match i % 4 {
        0 => format!("a file, number {i}"),
        1 => format!("Grüße {i} ☃"),
        2 => format!("{i:é>0$}", 5 + i % 100),
        _ => format!("{i}"),
    }
}

/// Make the changes `lines`.
fn change(machine: &mut Machine, lines: &[String], what: &str) {
    let args: Vec<&str> = std::iter::once("change")
        .chain(lines.iter().map(String::as_str))
        .collect();
    assert_eq!(run(machine, &args, what), Ok(()), "{what}");
}

impl Judges {
    /// Whether the folder at `path` of `disk` has an index.
    pub fn has_index(&self, disk: &[u8], path: &str) -> bool {
        let at = self.dir.join("indexed.img");
        write_sparse(&at, disk);
        let said = self.debugfs(&at, &format!("stat {path}"));
        let flags = said.split("Flags: 0x").nth(1).expect("its flags");
        let flags = flags.split_whitespace().next().unwrap();
        u32::from_str_radix(flags, 16).unwrap() & 0x1000 != 0
    }
}

/// The lines of `walk`, of files that have nothing but a name.
fn files(folder: &str, names: impl Iterator<Item = String>) -> Vec<String> {
    let mut lines: Vec<String> = names
        .map(|name| format!("{folder}/{name} File 420 0:0 1 0 0 cbf29ce484222325"))
        .collect();
    lines.sort();
    lines
}

/// Every kind of hash, with the names' bytes signed and unsigned.
#[test]
fn it_keeps_every_kind_of_index() {
    in_threads("ext4-index-kinds", 12, |i, judges| {
        let kind = ["legacy", "half_md4", "tea"][i % 3];
        let (flags, options) = (["1", "2"][i / 3 % 2], &OPTIONS[i / 6]);
        let what = format!("hash {kind}, flags {flags}, {options:?}");
        let path = judges.dir.join("kind.img");
        fs::write(&path, &*judges.empty(options, 64)).unwrap();
        for (field, value) in [("def_hash_version", kind), ("flags", flags)] {
            judges.debugfs(&path, &format!("set_super_value {field} {value}"));
        }
        // So many that the root gets full.
        let most = 6000;
        let mut lines = vec!["folder|/f".to_string()];
        for i in 0..most {
            lines.push(format!("file|/f/{}", name(i)));
            if i % 100 == 99 {
                lines.push("commit".into());
            }
        }
        let mut machine = Machine::on(&Arc::new(fs::read(&path).unwrap()));
        change(&mut machine, &lines, &what);
        judges.check(&machine.data, false, &what);
        assert!(judges.has_index(&machine.data, "/f"), "{what}");
        assert_eq!(levels(judges, &machine.data), 1, "{what}");
        let found = |machine: &Machine| {
            let mut lines = walk(&machine.data, &what);
            lines.retain(|line| !line.starts_with("/f Folder"));
            lines
        };
        same(&found(&machine), &files("/f", (0..most).map(name)), &what);

        // The index that e2fsprogs makes of them.
        fs::write(&path, &*machine.data).unwrap();
        tool(Command::new(&judges.e2fsck).arg("-fyD").arg(&path), &[0, 1]);
        for disk in [machine.data, Arc::new(fs::read(&path).unwrap())] {
            // Only a few of the folder's blocks are read to find a name, or that
            // there is none.
            for i in (0..most + 40).step_by(97) {
                let mut machine = Machine::on(&disk);
                let result = run(
                    &mut machine,
                    &["read", "0", "1", &format!("/f/{}", name(i))],
                    &what,
                );
                assert_eq!(result.is_ok(), i < most, "{what}: {result:?}");
                assert!(
                    machine.reads.len() < 60,
                    "{what}: {} sectors",
                    machine.reads.len()
                );
            }
            let mut machine = Machine::on(&disk);
            let mut lines = Vec::new();
            for i in 0..most / 3 {
                lines.push(format!("remove|/f/{}", name(3 * i)));
                if i % 4 == 0 {
                    lines.push(format!("rename|/f/{}|/f/{}", name(3 * i + 1), name(most + i)));
                }
                if i % 50 == 49 {
                    lines.push("commit".into());
                }
            }
            change(&mut machine, &lines, &what);
            judges.check(&machine.data, false, &what);
            assert!(judges.has_index(&machine.data, "/f"), "{what}");
            let left = (0..most)
                .filter(|i| i % 3 != 0 && i % 12 != 1)
                .chain((most..most + most / 3).step_by(4));
            same(&found(&machine), &files("/f", left.map(name)), &what);
        }
    });
}

/// How many levels of nodes the index of `/f` has below its root.
fn levels(judges: &Judges, disk: &[u8]) -> usize {
    usize::from(first_block(judges, disk)[0x1e])
}

/// How many nodes there are right below the root of the index of `/f`.
fn nodes(judges: &Judges, disk: &[u8]) -> usize {
    let block = first_block(judges, disk);
    usize::from(u16::from_le_bytes([block[0x22], block[0x23]]))
}

/// What `/f` starts with.
fn first_block(judges: &Judges, disk: &[u8]) -> Vec<u8> {
    let path = judges.dir.join("levels.img");
    write_sparse(&path, disk);
    let out = judges.dir.join("levels");
    judges.debugfs(&path, &format!("dump /f {}", out.display()));
    fs::read(&out).unwrap()
}

/// A crash while the folder gets its index, while its blocks are split, and
/// while the index gets another level, leaves all of a commit or none.
#[test]
fn a_crash_leaves_a_whole_index() {
    in_threads("ext4-index-crash", 4, |i, judges| {
        let options = &OPTIONS[i % 2];
        let what = format!("{options:?}, {i}");
        // Three fit in a block.
        let add = |from: usize, to: usize| {
            let mut lines: Vec<String> = (from..to).map(|i| format!("file|/f/{i:0>250}")).collect();
            lines.push("commit".into());
            lines
        };
        let mut machine = Machine::on(&judges.empty(options, 16));
        change(&mut machine, &["folder|/f".into(), "commit".into()], &what);
        let mut count = 0;
        if i >= 2 {
            // Up to where the next few names need the level.
            change(&mut machine, &add(0, 200), &what);
            count = 200;
            loop {
                let mut next = Machine::on(&machine.data);
                change(&mut next, &add(count, count + 8), &what);
                if levels(judges, &next.data) == 1 {
                    break;
                }
                machine = next;
                count += 8;
            }
        }
        let mut rng = Rng(i as u64 + 1);
        for round in 0..4 {
            let before = machine.data.clone();
            let mut lines = add(count, count + 4);
            if round > 0 {
                lines.insert(1, format!("remove|/f/{:0>250}", count - 1));
            }
            let mut next = Machine::on(&before);
            change(&mut next, &lines, &what);
            count += 4;
            let states = [walk(&before, &what), walk(&next.data, &what)];
            for (disk, at) in crashes(&before, &next.log, &mut rng) {
                let what = format!("{what}, round {round}: a crash after {at}");
                judges.check(&disk, true, &what);
                let theirs = walk(&judges.checked(), &what);
                assert!(states.contains(&theirs), "{what}");
                let mut machine = Machine::on(&disk);
                assert_eq!(run(&mut machine, &["change"], &what), Ok(()), "{what}");
                judges.check(&machine.data, false, &what);
                same(&walk(&machine.data, &what), &theirs, &what);
            }
            machine = next;
        }
        assert!(judges.has_index(&machine.data, "/f"), "{what}");
        assert_eq!(levels(judges, &machine.data), i / 2, "{what}");
    });
}

/// Damaged indexes give errors, or are not used, but never stop the program.
#[test]
fn damaged_indexes_do_not_stop_it() {
    in_threads("ext4-index-damaged", 40, |seed, judges| {
        // Without checksums, so that the damage gets to where it matters.
        let mut machine = Machine::on(&judges.empty(&OPTIONS[1], 16));
        let mut lines = vec!["folder|/f".to_string()];
        lines.extend((0..500).map(|i| format!("file|/f/{i:0>200}")));
        lines.push("commit".into());
        change(&mut machine, &lines, "a good disk");
        let good = machine.data;
        // The blocks of the folder that a few names lead through.
        let reads = |path: &str| {
            let mut machine = Machine::on(&good);
            let _ = run(&mut machine, &["read", "0", "1", path], "a good disk");
            machine.reads
        };
        let none = reads("/");
        let some: Vec<u64> = (0..5)
            .flat_map(|i| reads(&format!("/f/{i:0>200}")))
            .filter(|sector| !none.contains(sector))
            .collect();
        let mut lines: Vec<String> = (0..5).map(|i| format!("remove|/f/{i:0>200}")).collect();
        lines.extend((500..520).map(|i| format!("file|/f/{i:0>200}")));
        for round in 0..10 {
            let mut disk = good.clone();
            let mut rng = Rng((seed * 10 + round + 1) as u64);
            damage(&mut Arc::make_mut(&mut disk)[..], &some, &mut rng);
            let what = format!("damage {seed}.{round}");
            let _ = read(&disk, &["walk", "0"], &what);
            for line in &lines {
                let _ = run(&mut Machine::on(&disk), &["change", line, "commit"], &what);
            }
        }
    });
}

/// A folder that has many names, but no index, gets one; and one whose index
/// has no room left refuses more names.
#[test]
fn indexes_come_and_fill_up() {
    in_threads("ext4-index-comes", 2 * OPTIONS.len(), |i, judges| {
        let options = &OPTIONS[i % 2];
        let what = format!("{options:?}, {i}");
        let long = |i: usize| format!("{i:0>250}");
        let add = |from: usize, to: usize| {
            let mut lines = Vec::new();
            for i in from..to {
                lines.push(format!("link|/file|/f/{}", long(i)));
                if i % 50 == 49 {
                    lines.push("commit".to_string());
                }
            }
            lines
        };
        let end = |mut lines: Vec<String>| {
            lines.push("commit".into());
            lines
        };
        let disk = judges.empty(options, 64);
        let start = ["file|/file".to_string(), "folder|/f".into()];
        let path = judges.dir.join("comes.img");
        let feature = |disk: &[u8], feature: &str| {
            fs::write(&path, disk).unwrap();
            judges.debugfs(&path, &format!("feature {feature}"));
            Arc::new(fs::read(&path).unwrap())
        };
        let (machine, count) = if i < 2 {
            let mut machine = Machine::on(&feature(&disk, "-dir_index"));
            change(&mut machine, &end([start.to_vec(), add(0, 2400)].concat()), &what);
            assert!(!judges.has_index(&machine.data, "/f"), "{what}");
            let mut machine = Machine::on(&feature(&machine.data, "dir_index"));
            change(&mut machine, &end(add(2400, 2410)), &what);
            assert!(judges.has_index(&machine.data, "/f"), "{what}");
            judges.check(&machine.data, false, &what);
            // Two names fit in what a new index fills of a block, and 126
            // blocks in a node. (The names after that split a few.)
            assert_eq!(levels(judges, &machine.data), 1, "{what}");
            let nodes = nodes(judges, &machine.data);
            assert!((10..=12).contains(&nodes), "{what}: {nodes} nodes");
            (machine, 2410)
        } else {
            // Linux finds the index of such names full at 20,772.
            let mut machine = Machine::on(&disk);
            change(
                &mut machine,
                &end([start.to_vec(), add(0, 15_000)].concat()),
                &what,
            );
            assert!(judges.has_index(&machine.data, "/f"), "{what}");
            let more = add(15_000, 40_000);
            let args: Vec<&str> = std::iter::once("change")
                .chain(more.iter().map(String::as_str))
                .collect();
            machine.lines.clear();
            let why = "the folder has as many names as its index has room for";
            assert_eq!(run(&mut machine, &args, &what), Err(why.into()), "{what}");
            judges.check(&machine.data, false, &what);
            assert!(judges.has_index(&machine.data, "/f"), "{what}");
            let count = 15_000 + 50 * machine.lines.len();
            (machine, count)
        };
        let mut found = walk(&machine.data, &what);
        found.retain(|line| line.starts_with("/f/"));
        let names: Vec<&str> = found.iter().map(|line| &line[3..253]).collect();
        let wanted: Vec<String> = (0..count).map(long).collect();
        assert!(names == wanted, "{what}: other names");
    });
}

/// A folder of thousands of full blocks and no index gets one if that has room
/// for twice as many names, and takes more names either way.
#[test]
fn a_huge_folder_gets_an_index_or_stays_without() {
    in_threads("ext4-index-huge", 2, |i, judges| {
        let mut options = OPTIONS[1].to_vec();
        options.extend(["-J", "size=32"]);
        // The index has room for 123 * 126 blocks, and a new one fills two
        // thirds of each.
        let (blocks, fits) = [(5100, true), (5300, false)][i];
        let what = format!("{blocks} blocks");
        let mut machine = Machine::on(&judges.empty(&options, 128));
        let start = ["file|/file".to_string(), "commit".into()];
        change(&mut machine, &start, &what);

        let path = judges.dir.join("huge.img");
        fs::write(&path, &*machine.data).unwrap();
        // It is not the first inode where the disk has an orphan file.
        let said = judges.debugfs(&path, "stat /file");
        let number = said.split_whitespace().nth(1).expect("its number");
        let number: u32 = number.parse().unwrap();

        // e2fsck makes the file a good folder: with `.` and `..`, and the
        // right number of links.
        let mut data = Vec::new();
        for i in 0..3 * blocks {
            let size: u16 = if i % 3 == 2 { 1024 - 2 * 260 } else { 260 };
            data.extend(number.to_le_bytes());
            data.extend(size.to_le_bytes());
            data.extend([250, 1]);
            data.extend(format!("{i:0>250}").bytes());
            data.resize((i / 3) * 1024 + (i % 3) * 260 + usize::from(size), 0);
        }
        let from = judges.dir.join("entries");
        fs::write(&from, &data).unwrap();
        judges.debugfs(&path, &format!("write {} f", from.display()));
        judges.debugfs(&path, "set_inode_field f mode 040755");
        // With the feature, it would make the index itself.
        judges.debugfs(&path, "feature -dir_index");
        tool(Command::new(&judges.e2fsck).arg("-fy").arg(&path), &[0, 1]);
        judges.debugfs(&path, "feature dir_index");

        let mut machine = Machine::on(&Arc::new(fs::read(&path).unwrap()));
        assert!(!judges.has_index(&machine.data, "/f"), "{what}");
        let names = |machine: &Machine| {
            let mut lines = walk(&machine.data, &what);
            lines.retain(|line| line.starts_with("/f/"));
            lines.len()
        };
        let before = names(&machine);
        assert!(before >= 3 * blocks - 6, "{what}: {before} names");
        let mut lines: Vec<String> = (0..20).map(|i| format!("link|/file|/f/{i:x>250}")).collect();
        lines.push("commit".into());
        change(&mut machine, &lines, &what);
        judges.check(&machine.data, false, &what);
        assert_eq!(judges.has_index(&machine.data, "/f"), fits, "{what}");
        assert_eq!(names(&machine), before + 20, "{what}");
        if fits {
            let nodes = nodes(judges, &machine.data);
            assert!((60..=66).contains(&nodes), "{what}: {nodes} nodes");
        }
    });
}
