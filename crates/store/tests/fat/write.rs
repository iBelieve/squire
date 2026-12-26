//! What the library writes: `fsck.fat` has to find nothing wrong with it,
//! mtools and the reader have to find all of it, and a crash at any moment
//! has to leave each file as it was or as it should be.

use crate::common::{bytes, sum};
use crate::{FAT12, FAT16, FAT32, KINDS, Kind, Machine, Op, Rng, Tools, fat_tools, read, run, tool, walk};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

const SECTOR: usize = 512;

/// What a disk should have on it: each path's time, and its contents if it
/// is a file.
#[derive(Clone, Default)]
struct Model {
    names: BTreeMap<String, (u64, Option<Vec<u8>>)>,
    now: u64,
}

/// The folder `path` is in.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').unwrap().0
}

impl Model {
    /// The change that `line`, of `program/main.sq`, makes.
    fn change(&mut self, line: &str) {
        let parts: Vec<&str> = line.split('|').collect();
        let number = |i: usize| parts[i].parse::<usize>().unwrap();
        let path = parts[1].to_string();
        match parts[0] {
            "time" => self.now = number(1) as u64,
            "save" | "parts" => {
                let data = bytes(number(2), number(3) as u8);
                self.names.insert(path, (self.now, Some(data)));
            }
            "folder" => {
                self.names.insert(path, (self.now, None));
            }
            "remove" => {
                self.names.remove(&path).unwrap();
            }
            "files" => {
                for i in 0..number(2) {
                    let name = format!("{path}/{}{i}", parts[3]);
                    self.names.insert(name, (self.now, Some(Vec::new())));
                }
            }
            "rename" | "replace" => {
                self.names.remove(parts[2]);
                let inside = format!("{path}/");
                self.names = std::mem::take(&mut self.names)
                    .into_iter()
                    .map(|(name, node)| {
                        if name == path || name.starts_with(&inside) {
                            (format!("{}{}", parts[2], &name[path.len()..]), node)
                        } else {
                            (name, node)
                        }
                    })
                    .collect();
            }
            "free" => {}
            other => panic!("{other}"),
        }
    }

    /// What `walk` should give.
    fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .names
            .iter()
            .map(|(path, (time, data))| match data {
                Some(data) => format!("{path} File {time}  {} {:016x}", data.len(), sum(data)),
                None => format!("{path} Folder {time} "),
            })
            .collect();
        lines.sort();
        lines
    }

    fn some(&self, rng: &mut Rng, folders: bool) -> Option<String> {
        let names = self
            .names
            .iter()
            .filter(|(_, (_, data))| data.is_none() == folders);
        let names: Vec<&String> = names.map(|(path, _)| path).collect();
        (!names.is_empty()).then(|| names[rng.below(names.len())].clone())
    }

    fn some_folder(&self, rng: &mut Rng) -> String {
        match rng.below(3) {
            0 => String::new(),
            _ => self
                .some(rng, true)
                .filter(|path| path.len() < 200)
                .unwrap_or_default(),
        }
    }

    /// A path that nothing has.
    fn new_path(&self, rng: &mut Rng) -> String {
        loop {
            let n = rng.below(100_000);
            let name = match rng.below(6) {
                0 => format!("{n:0>0$}", 5 + rng.below(240)),
                1 => format!("Grüße ☃ {n}"),
                2 => format!("F{n}.TXT"),
                3 => format!("a long name {n}.text"),
                4 => format!(".{n}+x"),
                _ => format!("f{n}"),
            };
            let path = format!("{}/{name}", self.some_folder(rng));
            // The names' case does not tell them apart.
            if !self.names.keys().any(|p| p.eq_ignore_ascii_case(&path)) {
                return path;
            }
        }
    }

    /// A change that can be made, if there is something for it.
    fn some_change(&self, rng: &mut Rng) -> Option<String> {
        let most = [10, 3000, 100_000, 300_000][rng.below(4)];
        let (len, seed) = (rng.below(most), rng.below(256));
        Some(match rng.below(22) {
            0..=5 => format!("save|{}|{len}|{seed}", self.new_path(rng)),
            6..=9 => format!("save|{}|{len}|{seed}", self.some(rng, false)?),
            10..=11 => {
                let each = 1 + len / (1 + rng.below(20));
                format!("parts|{}|{len}|{seed}|{each}", self.new_path(rng))
            }
            12..=13 => format!("folder|{}", self.new_path(rng)),
            14..=15 => format!("remove|{}", self.some(rng, false)?),
            16 => {
                let folder = self.some(rng, true)?;
                if self.names.keys().any(|path| parent(path) == folder) {
                    return None;
                }
                format!("remove|{folder}")
            }
            17..=18 => format!("rename|{}|{}", self.some(rng, false)?, self.new_path(rng)),
            19..=20 => {
                let (file, other) = (self.some(rng, false)?, self.some(rng, false)?);
                if file == other {
                    return None;
                }
                format!("replace|{file}|{other}")
            }
            _ => {
                let folder = self.some(rng, true)?;
                let to = self.new_path(rng);
                if to.starts_with(&format!("{folder}/")) {
                    return None;
                }
                format!("rename|{folder}|{to}")
            }
        })
    }
}

/// `count` changes picked at random.
fn script(seed: u64, count: usize) -> Vec<String> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed + 1));
    let mut model = Model::default();
    let mut lines = Vec::new();
    while lines.len() < count {
        let line = if lines.len() % 7 == 0 {
            format!("time|{}", 1_000_000_000 + lines.len() * 86_402)
        } else if let Some(line) = model.some_change(&mut rng) {
            line
        } else {
            continue;
        };
        model.change(&line);
        lines.push(line);
    }
    lines
}

/// What is on a disk before each of `lines`, and after the last one.
fn states(lines: &[String]) -> Vec<Model> {
    let mut states = vec![Model::default()];
    for line in lines {
        let mut model = states[states.len() - 1].clone();
        model.change(line);
        states.push(model);
    }
    states
}

fn change(disk: &Arc<Vec<u8>>, lines: &[String], what: &str) -> Machine {
    let mut machine = Machine::on(disk);
    let mut args = vec!["change"];
    args.extend(lines.iter().map(String::as_str));
    assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}: {lines:#?}");
    machine
}

fn assert_lines(found: &[String], wanted: &[String], what: &str) {
    for (found, wanted) in found.iter().zip(wanted) {
        assert_eq!(found, wanted, "{what}");
    }
    assert_eq!(found.len(), wanted.len(), "{what}");
}

impl Tools {
    fn empty(&self, kind: &Kind) -> Arc<Vec<u8>> {
        Arc::new(fs::read(self.disk(kind)).unwrap())
    }

    /// Fail unless mtools find what `model` has on `disk`.
    fn compare(&self, disk: &[u8], model: &Model, what: &str) {
        let path = self.dir.join("written.img");
        fs::write(&path, disk).unwrap();
        let out = self.dir.join("copied");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir(&out).unwrap();
        let mut copy = self.mtool(&self.mcopy, &path);
        tool(copy.args(["-s", "-m", "-n", "::/"]).arg(&out), &[0]);
        let mut count = 0;
        fn walk(dir: &Path, count: &mut usize) {
            for entry in fs::read_dir(dir).unwrap() {
                *count += 1;
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, count);
                }
            }
        }
        walk(&out, &mut count);
        assert_eq!(count, model.names.len(), "{what}");
        for (name, (_, data)) in &model.names {
            let path = out.join(&name[1..]);
            match data {
                Some(data) => assert!(fs::read(&path).unwrap() == *data, "{what}: {name}"),
                None => assert!(path.is_dir(), "{what}: {name}"),
            }
        }
    }
}

#[test]
fn it_writes_what_it_is_told() {
    let Some(tools) = fat_tools("fat-write") else {
        return;
    };
    for (i, kind) in KINDS.iter().enumerate() {
        let empty = tools.empty(kind);
        for seed in 0..3 {
            let what = format!("{}, changes {seed}", kind.name);
            let lines = script(seed * 10 + i as u64, 80);
            let machine = change(&empty, &lines, &what);
            tools.check(&machine.data, &what);
            let states = states(&lines);
            let last = states.last().unwrap();
            assert_lines(&walk(&machine.data, &what), &last.lines(), &what);
            tools.compare(&machine.data, last, &what);
        }
    }
}

/// It counts what is free once, and keeps that right through what it changes,
/// whatever the volume says.
#[test]
fn it_knows_how_much_room_is_free() {
    let Some(tools) = fat_tools("fat-free") else {
        return;
    };
    for (i, kind) in KINDS.iter().enumerate() {
        let what = kind.name;
        let mut empty = tools.empty(kind).to_vec();
        let wide = kind.args.contains(&"32");
        // Where FAT32 says how many are free.
        let info = usize::from(u16::from_le_bytes([empty[11], empty[12]])) + 488;
        if wide {
            assert_eq!(empty[info - 4..info], *b"rrAa", "{what}");
            empty[info..info + 4].copy_from_slice(&7u32.to_le_bytes());
        }
        let mut lines = script(100 + i as u64, 60);
        // Before the first change, in between, and after the last.
        for at in [60, 30, 0] {
            lines.insert(at, "free|".into());
        }
        let empty = Arc::new(empty);
        let machine = change(&empty, &lines, what);
        let printed: Vec<String> = machine
            .printed()
            .into_iter()
            .filter(|line| line != "done")
            .collect();
        let half = change(&empty, &lines[..31], what);
        let by_fsck = [&empty, &half.data, &machine.data].map(|disk| tools.free(disk, what));
        assert_eq!(printed, by_fsck.map(|free| free.to_string()), "{what}");
        let again = read(&machine.data, &["free"], what);
        assert_eq!(again, (vec![by_fsck[2].to_string()], Ok(())), "{what}");
        // The volume says it right now.
        tools.check(&machine.data, what);
    }
}

/// What it puts on a disk that others wrote, and what it leaves alone.
#[test]
fn it_changes_what_mtools_wrote() {
    let Some(tools) = fat_tools("fat-change") else {
        return;
    };
    for kind in &KINDS {
        let full = Arc::new(tools.full_disk(kind));
        let what = kind.name;
        let mut wanted = walk(&full, what);
        let lines = [
            "time|1500000000",
            "save|/SMALL.TXT|70000|3",
            "remove|/many/a file, number 77",
            "rename|/a folder/b|/many/moved",
            "rename|/upper.txt|/Upper.txt",
            "save|/other|70000|4",
            "replace|/other|/SMALL.TXT",
            "save|/many/moved/c/new|10|1",
        ]
        .map(String::from);
        let machine = change(&full, &lines, what);
        tools.check(&machine.data, what);

        // A new case does not change the short name.
        assert!(
            !machine.data.windows(11).any(|name| name == b"UPPER~1 TXT"),
            "{what}"
        );

        wanted
            .retain(|line| !line.starts_with("/small.txt ") && !line.starts_with("/many/a file, number 77 "));
        let mut wanted: Vec<String> = wanted
            .iter()
            .map(|line| {
                line.replace("/a folder/b", "/many/moved")
                    .replace("/UPPER.TXT", "/Upper.txt")
            })
            .collect();
        let line =
            |name: &str, data: &[u8]| format!("{name} File 1500000000  {} {:016x}", data.len(), sum(data));
        wanted.push(line("/small.txt", &bytes(70000, 4)));
        wanted.push(line("/many/moved/C/new", &bytes(10, 1)));
        wanted.sort();
        assert_lines(&walk(&machine.data, what), &wanted, what);
    }
}

#[test]
fn it_refuses_what_it_cannot_write() {
    let Some(tools) = fat_tools("fat-refuse-write") else {
        return;
    };
    let path = tools.disk(&FAT16);
    let made = ["folder|/a", "folder|/a/b", "save|/a/file|5|5", "save|/kept|5|5"].map(String::from);
    let machine = change(&Arc::new(fs::read(&path).unwrap()), &made, "made");
    fs::write(&path, &*machine.data).unwrap();
    let mut mark = tools.mtool(&tools.mattrib, &path);
    tool(mark.args(["+r", "::/kept"]), &[0]);
    let disk = Arc::new(fs::read(&path).unwrap());
    let long = format!("save|/{}|0|0", "x".repeat(256));
    let refused = [
        ("save|/a|0|0", "'/a' is a folder"),
        ("save|/no/x|0|0", "there is no folder 'no' in '/no/x'"),
        ("save|/a/file/x|0|0", "there is no folder 'file' in '/a/file/x'"),
        ("save|/|0|0", "the root folder cannot change"),
        ("save|/a:b|0|0", "'a:b' cannot be a name: FAT has none with ':'"),
        (&long, "a name has at most 255 characters"),
        ("save|/kept|0|0", "'kept' is marked read-only"),
        ("remove|/kept", "'kept' is marked read-only"),
        ("remove|/no", "there is nothing named 'no'"),
        ("remove|/a", "the folder '/a' is not empty"),
        ("folder|/A", "there is something named 'A' already"),
        ("rename|/a/file|/KEPT", "there is something named 'KEPT' already"),
        ("rename|/a|/a/b/c", "a folder cannot move into itself"),
        ("rename|/no|/a/x", "there is nothing named 'no'"),
        ("fill|/", "the disk is full"),
    ];
    let lines: Vec<String> = refused.iter().map(|(line, _)| format!("!{line}")).collect();
    let mut machine = Machine::on(&disk);
    let mut args = vec!["change"];
    args.extend(lines.iter().map(String::as_str));
    assert_eq!(run(&mut machine, &args, "refused"), Ok(()));
    let mut printed = machine.printed();
    printed.retain(|line| line != "done");
    assert_eq!(printed, refused.map(|(_, why)| why));
    // Nothing has changed, and no room is lost.
    assert_lines(&walk(&machine.data, "refused"), &walk(&disk, "before"), "refused");
    tools.check(&machine.data, "refused");
}

/// Folders grow by clusters, but not the root of FAT12 and FAT16.
#[test]
fn it_fills_folders() {
    let Some(tools) = fat_tools("fat-folders") else {
        return;
    };
    let lines = |folder: &str| {
        let make = format!("files|{folder}|300|a rather long name, ");
        vec!["time|1000000000".to_string(), "folder|/sub".into(), make]
    };
    for (kind, folder) in [(&FAT32, ""), (&FAT32, "/sub"), (&FAT12, "/sub")] {
        let lines = lines(folder);
        let machine = change(&tools.empty(kind), &lines, kind.name);
        let mut model = Model::default();
        lines.iter().for_each(|line| model.change(line));
        assert_lines(&walk(&machine.data, kind.name), &model.lines(), kind.name);
        tools.check(&machine.data, kind.name);
    }
    let mut machine = Machine::on(&tools.empty(&FAT12));
    let lines = lines("");
    let mut args = vec!["change"];
    args.extend(lines.iter().map(String::as_str));
    assert_eq!(
        run(&mut machine, &args, "root"),
        Err("the root folder is full: it cannot grow on a disk like this".into())
    );
    tools.check(&machine.data, "a full root folder");
}

#[test]
fn a_crash_leaves_the_old_file_or_the_new_one_on_fat12() {
    crash("fat-crash-12", &FAT12, &script(12, 40), 2);
}

#[test]
fn a_crash_leaves_the_old_file_or_the_new_one_on_fat16() {
    crash("fat-crash-16", &FAT16, &script(16, 40), 2);
}

#[test]
fn a_crash_leaves_the_old_file_or_the_new_one_on_fat32() {
    crash("fat-crash-32", &FAT32, &script(32, 60), 2);
}

/// A file that takes another's place, and a folder an empty one's.
#[test]
fn a_crash_while_replacing_leaves_both_or_the_new_one() {
    let lines = [
        "time|1000000000",
        "folder|/a",
        "folder|/b",
        "save|/a/x|40000|1",
        "save|/y|20000|2",
        "replace|/y|/a/x",
        "save|/a/z|300|3",
        "replace|/a/z|/a/x",
        "replace|/a|/b",
    ]
    .map(String::from);
    for kind in &KINDS {
        crash_after("fat-crash-replace", kind, &lines, 5, 8);
    }
}

/// Each file takes 6 slots, and a cluster has 32.
#[test]
fn a_crash_leaves_a_folder_that_grows_whole() {
    let make = |i| format!("save|/sub/a name that takes some slots, for a folder that grows {i}|0|0");
    let lines: Vec<String> = ["time|1000000000".into(), "folder|/sub".into()]
        .into_iter()
        .chain((0..11).map(make))
        .collect();
    crash("fat-crash-folder", &FAT16, &lines, 8);
}

/// A root folder that is full to its last slot, but for gaps that cross
/// sectors of 16 slots. The first slot has the volume's name.
fn full_root(name: &'static str, test: &str, bits: &'static str) {
    let kind = Kind {
        name,
        kib: if bits == "12" { 1 << 10 } else { 5 << 10 },
        args: match bits {
            "12" => &["-F", "12", "-s", "1", "-r", "64"],
            _ => &["-F", "16", "-s", "1", "-r", "64"],
        },
    };
    let remove = |slots: std::ops::Range<u32>| slots.map(|slot| format!("remove|/F{slot}"));
    // Names of so many slots, one of which is the file's own.
    let name = |slots: usize| {
        let mut name = "thirteen char".repeat(slots - 1);
        name.truncate(255);
        name
    };
    let long = |slots, seed: u32| format!("save|/{}|900|{seed}", name(slots));
    let mut lines = vec!["time|1000000000".to_string()];
    lines.extend((1..45).map(|slot| format!("save|/F{slot}|{}|{slot}", slot % 3 * 300)));
    // Gaps for what the checks add, each too small for the names below.
    for slot in [2, 5, 8, 11] {
        lines.extend(remove(slot..slot + 2));
    }
    lines.extend(remove(43..45).chain(remove(14..18)).chain(remove(19..35)));
    let made = lines.len();
    // From before the end, slot 45, to the last slot.
    lines.push(long(21, 1));
    // In the middle.
    lines.push(format!("folder|/{}", name(16)));
    lines.push(long(4, 2));
    crash_after(test, &kind, &lines, made, 32);
}

#[test]
fn a_crash_leaves_a_full_root_folder_whole_on_fat12() {
    full_root("FAT12 with a small root folder", "fat-crash-root-12", "12");
}

#[test]
fn a_crash_leaves_a_full_root_folder_whole_on_fat16() {
    full_root("FAT16 with a small root folder", "fat-crash-root-16", "16");
}

/// On FAT12 the entry of a folder's last cluster can be in two sectors: that
/// of cluster 341 has 4 bits in the first one, and that of 682 has 8.
#[test]
fn a_crash_leaves_a_folder_that_grows_whole_on_fat12() {
    let kind = Kind {
        name: "FAT12 with small clusters",
        kib: 1 << 10,
        args: &["-F", "12", "-s", "1"],
    };
    for last in [341, 682] {
        // The first cluster is 2.
        let before = format!("save|/before|{}|1", (last - 2) * SECTOR);
        let make = |i| format!("save|/sub/a name that takes some slots, for a folder that grows {i}|0|0");
        let lines: Vec<String> = ["time|1000000000".into(), before, "folder|/sub".into()]
            .into_iter()
            .chain((0..5).map(make))
            .collect();
        crash("fat-crash-two-sectors", &kind, &lines, 12);
    }
}

/// What another system left without closing it.
#[test]
fn it_does_not_write_to_what_is_not_in_order() {
    let Some(tools) = fat_tools("fat-order") else {
        return;
    };
    for (kind, at) in [(&FAT12, 37), (&FAT16, 37), (&FAT32, 65), (&FAT16, 1027)] {
        let mut disk = tools.empty(kind).to_vec();
        disk[at] ^= if at < 512 { 1 } else { 0x80 };
        let (_, said) = tools.fsck(&disk, "-n");
        assert!(said.contains("Dirty bit is set"), "{}: {said}", kind.name);
        let mut machine = Machine::on(&Arc::new(disk));
        let result = run(&mut machine, &["change", "save|/a|0|0"], kind.name);
        assert!(result.unwrap_err().contains("has to be checked"), "{}", kind.name);
    }
}

/// Write some of `ops`, which were not made durable: each sector of them,
/// or not.
fn torn(disk: &mut [u8], ops: &[Op], rng: &mut Rng) {
    let odds = [0, 1, 2, 3, 4][rng.below(5)];
    for op in ops {
        let Op::Write(sector, data) = op else { continue };
        for (i, part) in data.chunks(SECTOR).enumerate() {
            if rng.below(4) < odds {
                let at = (*sector as usize + i) * SECTOR;
                disk[at..at + SECTOR].copy_from_slice(part);
            }
        }
    }
}

/// Cut some changes short after each flush, `times` times, with any of the
/// sectors after it written: there is what was there before the change, or
/// after it.
fn crash(test: &str, kind: &Kind, lines: &[String], times: usize) {
    crash_after(test, kind, lines, 0, times);
}

/// The same for the changes from `lines[first]` on.
fn crash_after(test: &str, kind: &Kind, lines: &[String], first: usize, times: usize) {
    let Some(tools) = fat_tools(test) else { return };
    let empty = tools.empty(kind);
    let states = states(lines);
    let machine = change(&empty, lines, kind.name);
    // How long the log was after each change.
    let done: Vec<usize> = machine.lines.iter().map(|(_, at)| *at).collect();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    // Each thread goes through the whole log, and checks its share.
    let share = |thread: usize| {
        let tools = fat_tools(&format!("{test}-{thread}")).unwrap();
        let mut disk = empty.to_vec();
        let mut from = 0;
        let mut crashes = 0;
        while from < machine.log.len() {
            let flush = machine.log[from..].iter().position(|op| matches!(op, Op::Flush));
            let end = from + flush.expect("a flush at the end");
            let now = done.iter().filter(|&&at| at <= from).count();
            let what = format!("{}, a crash at {from} in {}", kind.name, lines[now]);
            for _ in 0..if now < first { 0 } else { times } {
                crashes += 1;
                if crashes % threads != thread {
                    continue;
                }
                let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(crashes as u64));
                let mut torn_disk = disk.clone();
                torn(&mut torn_disk, &machine.log[from..end], &mut rng);
                tools.check_crashed(torn_disk, &states[now], &states[now + 1], &lines[now], &what);
            }
            for op in &machine.log[from..end] {
                if let Op::Write(sector, data) = op {
                    let at = *sector as usize * SECTOR;
                    disk[at..at + data.len()].copy_from_slice(data);
                }
            }
            from = end + 1;
        }
        assert!(disk == *machine.data);
    };
    std::thread::scope(|scope| {
        for thread in 0..threads {
            let share = &share;
            scope.spawn(move || share(thread));
        }
    });
}

impl Tools {
    fn check_crashed(&self, disk: Vec<u8>, before: &Model, after: &Model, line: &str, what: &str) {
        let disk = Arc::new(disk);
        let found = walk(&disk, what);
        // A rename can leave both names, of which the new one leads to what
        // moved already.
        let renamed = line.starts_with("rename") || line.starts_with("replace");
        let mut kept = before.clone();
        if renamed {
            kept.names.remove(line.rsplit('|').next().unwrap());
        }
        let (before, kept, after) = (before.lines(), kept.lines(), after.lines());
        let both = renamed
            && found != before
            && found != after
            && kept.iter().chain(&after).all(|line| found.contains(line));
        assert!(
            found == before || found == after || both,
            "{what}: {found:#?} is neither {before:#?} nor {after:#?}"
        );

        // What there is to repair is no harm to any file, unless one has two
        // names.
        if !both {
            let repaired = self.repaired(&disk, what);
            self.check(&repaired, what);
            let mut left = walk(&Arc::new(repaired), what);
            // Clusters that nothing uses become files.
            left.retain(|line| !line.starts_with("/FSCK0"));
            assert_lines(&left, &found, what);
        }

        // It can go on from there, unless there are both names.
        let mut machine = Machine::on(&disk);
        let more = ["change", "save|/after|3000|1"];
        let result = run(&mut machine, &more, what);
        if renamed {
            assert!(!both || result.is_err(), "{what}");
        } else {
            assert_eq!(result, Ok(()), "{what}");
            let repaired = self.repaired(&machine.data, what);
            let left = walk(&Arc::new(repaired), what);
            assert!(found.iter().all(|line| left.contains(line)), "{what}");
        }
    }
}
