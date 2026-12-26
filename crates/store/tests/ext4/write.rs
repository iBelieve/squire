//! What the library writes: `e2fsck` has to find nothing wrong with it, the
//! reader has to find all of it, and a crash at any moment has to leave all
//! changes of a commit, or none.

use crate::common::{Judges, bytes, judges, sum, write_sparse};
use crate::machine::crashes;
use crate::{Machine, Op, Rng, damage, run, tool, walk};
use squire_store::{MKE2FS_ARGS, SECTOR_SIZE};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

/// What a disk should have on it.
#[derive(Clone)]
pub struct Model {
    /// What each path is: `files`' key of it, or none if it is a folder.
    pub names: BTreeMap<String, Option<usize>>,
    pub files: BTreeMap<usize, Node>,
    /// The folders, by path; the root's is "".
    pub folders: BTreeMap<String, Node>,
    /// What was written ahead for a file to come.
    ahead: Vec<u8>,
    next: usize,
    now: u64,
}

/// A file's contents, or none of a folder, and what else is known of it.
#[derive(Clone, Default)]
pub struct Node {
    data: Arc<Vec<u8>>,
    pub modified: u64,
    attributes: BTreeMap<String, String>,
}

/// The folder `path` is in.
fn parent(path: &str) -> &str {
    path.rsplit_once('/').unwrap().0
}

/// How deep names can be for `program/main.sq` to print them.
const DEEPEST: usize = 9;

fn level(path: &str) -> usize {
    path.matches('/').count()
}

/// Whether `path` is `folder`, or in it.
fn is_in(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

impl Model {
    fn new() -> Model {
        let folders = ["", "/lost+found"].map(|path| (path.to_string(), Node::default()));
        Model {
            names: BTreeMap::from([("/lost+found".to_string(), None)]),
            files: BTreeMap::new(),
            folders: BTreeMap::from(folders),
            ahead: Vec::new(),
            next: 0,
            now: 0,
        }
    }

    /// The change that `line`, of `program/changes.sq`, makes.
    fn change(&mut self, line: &str) {
        let parts: Vec<&str> = line.split('|').collect();
        let number = |i: usize| parts[i].parse::<usize>().unwrap();
        let path = parts[1].to_string();
        let now = self.now;
        match parts[0] {
            "time" => self.now = number(1) as u64,
            "file" => {
                self.files.insert(
                    self.next,
                    Node {
                        modified: now,
                        ..Node::default()
                    },
                );
                self.enter(path, Some(self.next));
                self.next += 1;
            }
            "contents" => self.ahead.extend(bytes(number(1), number(2) as u8)),
            "place" => {
                self.change(&format!("file|{path}"));
                let data = std::mem::take(&mut self.ahead);
                self.put(&path, 0, &data);
            }
            "folder" => {
                let node = Node {
                    modified: now,
                    ..Node::default()
                };
                self.folders.insert(path.clone(), node);
                self.enter(path, None);
            }
            "write" if number(3) > 0 => {
                let data = bytes(number(3), number(4) as u8);
                self.put(&path, number(2), &data);
            }
            "write" => {}
            "scatter" => {
                for i in 0..number(2) {
                    self.put(&path, i * number(3), b"!");
                }
            }
            "magic" => self.put(&path, 0, &[0xc0, 0x3b, 0x39, 0x98]),
            "truncate" => {
                let node = self.node(&path);
                Arc::make_mut(&mut node.data).resize(number(2), 0);
                node.modified = now;
            }
            "remove" => {
                if let Some(id) = self.leave(&path) {
                    if !self.names.values().any(|&other| other == Some(id)) {
                        self.files.remove(&id);
                    }
                } else {
                    self.folders.remove(&path);
                }
            }
            "link" => {
                let id = self.names[&path];
                self.enter(parts[2].to_string(), id);
            }
            "rename" => {
                let to = parts[2].to_string();
                if let Some(old) = self.names.get(&to) {
                    // Two names of the same file stay; another file goes.
                    if to == path || old.is_some() && *old == self.names[&path] {
                        return;
                    }
                    self.change(&format!("remove|{to}"));
                }
                let id = self.leave(&path);
                self.enter(to.clone(), id);
                if id.is_none() {
                    // All that is in the folder moves along.
                    let moved = |p: &String| format!("{to}{}", &p[path.len()..]);
                    let of = |p: &String| is_in(p, &path);
                    self.names = std::mem::take(&mut self.names)
                        .into_iter()
                        .map(|(p, id)| (if of(&p) { moved(&p) } else { p }, id))
                        .collect();
                    self.folders = std::mem::take(&mut self.folders)
                        .into_iter()
                        .map(|(p, node)| (if of(&p) { moved(&p) } else { p }, node))
                        .collect();
                }
            }
            "set" => {
                let (name, value) = (parts[2].to_string(), parts[3].to_string());
                self.node(&path).attributes.insert(name, value);
            }
            "unset" => {
                self.node(&path).attributes.remove(parts[2]);
            }
            other => panic!("{other}"),
        }
    }

    fn node(&mut self, path: &str) -> &mut Node {
        match self.names.get(path) {
            Some(Some(id)) => self.files.get_mut(id).unwrap(),
            _ => self.folders.get_mut(path).unwrap(),
        }
    }

    fn put(&mut self, path: &str, start: usize, data: &[u8]) {
        let now = self.now;
        let node = self.node(path);
        node.modified = now;
        let all = Arc::make_mut(&mut node.data);
        all.resize(all.len().max(start + data.len()), 0);
        all[start..start + data.len()].copy_from_slice(data);
    }

    fn enter(&mut self, path: String, id: Option<usize>) {
        let now = self.now;
        self.node(parent(&path)).modified = now;
        assert!(self.names.insert(path, id).is_none());
    }

    fn leave(&mut self, path: &str) -> Option<usize> {
        let now = self.now;
        self.node(parent(path)).modified = now;
        self.names.remove(path).unwrap()
    }

    /// What `walk` should give.
    pub fn lines(&self) -> Vec<String> {
        let mut sums = BTreeMap::new();
        for (id, node) in &self.files {
            sums.insert(id, sum(&node.data));
        }
        let mut lines = Vec::new();
        for (path, id) in &self.names {
            if path == "/lost+found" {
                continue;
            }
            let (node, about) = match id {
                Some(id) => {
                    let node = &self.files[id];
                    let links = self.names.values().filter(|&&other| other == Some(*id)).count();
                    let size = node.data.len();
                    (
                        node,
                        (
                            format!("File 420 0:0 {links}"),
                            format!("{size} {:016x}", sums[id]),
                        ),
                    )
                }
                None => {
                    let folders = self.folders.keys().filter(|p| !p.is_empty() && parent(p) == path);
                    let links = 2 + folders.count();
                    (
                        &self.folders[path],
                        (format!("Folder 493 0:0 {links}"), String::new()),
                    )
                }
            };
            let hex = |value: &str| value.bytes().map(|b| format!("{b:02x}")).collect::<String>();
            let attributes = node.attributes.iter();
            let mut attributes: Vec<_> = attributes
                .map(|(name, v)| format!(" {name}={}", hex(v)))
                .collect();
            attributes.sort();
            let attributes = attributes.concat();
            lines.push(format!(
                "{path} {} {}{attributes} {}",
                about.0, node.modified, about.1
            ));
        }
        lines.sort();
        lines
    }
}

/// Changes picked at random, and what they should make of a disk.
pub struct Script {
    pub rng: Rng,
    pub model: Model,
    /// The changes, a commit after each batch of them.
    pub lines: Vec<String>,
    /// What is on the disk at the start, and after each commit.
    pub states: Vec<Model>,
    /// The most bytes that one file's attributes take.
    attributes: usize,
    /// The first time that changes have.
    start: u64,
    /// Whether contents were written ahead that no file has yet.
    ahead: bool,
}

impl Script {
    pub fn new(seed: u64, disk: &DiskKind) -> Script {
        Script {
            rng: Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed + 1)),
            model: Model::new(),
            lines: Vec::new(),
            states: vec![Model::new()],
            attributes: disk.attributes,
            start: disk.start,
            ahead: false,
        }
    }

    /// Start with no lines, for a volume that is opened again.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.model.ahead.clear();
        self.ahead = false;
    }

    fn some_folder(&mut self) -> String {
        let folders = self.model.folders.keys();
        let near: Vec<&String> = folders
            .filter(|p| p.len() < 300 && level(p) < DEEPEST && *p != "/lost+found")
            .collect();
        near[self.rng.below(near.len())].clone()
    }

    fn some_file(&mut self) -> Option<String> {
        let names = self.model.names.iter().filter(|(_, id)| id.is_some());
        let files: Vec<&String> = names.map(|(path, _)| path).collect();
        (!files.is_empty()).then(|| files[self.rng.below(files.len())].clone())
    }

    /// Whether `folder` can move into `to`, or take its place, with nothing in
    /// it then too deep.
    fn fits(&self, folder: &str, to: &str) -> bool {
        let inside = self.model.names.keys().filter(|p| is_in(p, folder));
        let height = inside.map(|p| level(p)).max().unwrap() - level(folder);
        level(to) + 1 + height <= DEEPEST
    }

    fn empty_folder(&mut self) -> Option<String> {
        let names = &self.model.names;
        let empty = |p: &&String| *p != "/lost+found" && !names.keys().any(|n| parent(n) == *p);
        let folders = self.model.folders.keys().filter(|p| !p.is_empty());
        let empty: Vec<&String> = folders.filter(empty).collect();
        (!empty.is_empty()).then(|| empty[self.rng.below(empty.len())].clone())
    }

    /// A path in a folder that nothing has.
    fn new_path(&mut self) -> String {
        let folder = self.some_folder();
        self.new_path_in(&folder)
    }

    fn new_path_in(&mut self, folder: &str) -> String {
        loop {
            let n = self.rng.below(100_000);
            let name = match self.rng.below(5) {
                0 => format!("{n:0>0$}", 5 + self.rng.below(180)),
                1 => format!("Grüße {n}"),
                _ => format!("{n}"),
            };
            let path = format!("{folder}/{name}");
            if !self.model.names.contains_key(&path) {
                return path;
            }
        }
    }

    /// A change that can be made, if there is something for it.
    fn some_change(&mut self) -> Option<String> {
        if self.ahead && self.rng.below(12) == 0 {
            self.ahead = false;
            return Some(format!("place|{}", self.new_path()));
        }
        Some(match self.rng.below(28) {
            0..=4 => format!("file|{}", self.new_path()),
            5..=6 => format!("folder|{}", self.new_path()),
            7..=12 => {
                let path = self.some_file()?;
                let size = self.model.node(&path).data.len();
                let start = match self.rng.below(4) {
                    0 => 0,
                    1 => size,
                    2 => self.rng.below(size + 1),
                    _ => (size + self.rng.below(50_000)).min(3_000_000),
                };
                let most = [10, 5000, 60_000, 200_000][self.rng.below(4)];
                let (len, seed) = (self.rng.below(most), self.rng.below(256));
                format!("write|{path}|{start}|{len}|{seed}")
            }
            13 => {
                // Every other block, so that its extents take blocks too.
                let path = self.some_file()?;
                format!("scatter|{path}|{}|8192", 1 + self.rng.below(30))
            }
            14..=15 => {
                let path = self.some_file()?;
                let size = self.model.node(&path).data.len();
                format!("truncate|{path}|{}", self.rng.below(size * 5 / 4 + 1))
            }
            16..=17 => format!("remove|{}", self.some_file()?),
            18 => {
                format!("remove|{}", self.empty_folder()?)
            }
            19 => format!("link|{}|{}", self.some_file()?, self.new_path()),
            20 => format!("rename|{}|{}", self.some_file()?, self.new_path()),
            21 => {
                let folder = self.some_folder();
                if folder.is_empty() {
                    return None;
                }
                let to = self.new_path_in(parent(&folder));
                format!("rename|{folder}|{to}")
            }
            22 => {
                let path = self.some_file().unwrap_or_default();
                let name = ["user.a", "user.colour", "trusted.b", "security.c"][self.rng.below(4)];
                let room = self.attributes / 4;
                let len = [room.min(20), room][self.rng.below(2)];
                let len = self.rng.below(len);
                let letter = ["x", "y"][self.rng.below(2)];
                format!("set|{path}|{name}|{}", letter.repeat(len))
            }
            23 => format!("magic|{}", self.some_file()?),
            24 => {
                // To another folder, with all that is in it.
                let (folder, to) = (self.some_folder(), self.some_folder());
                if folder.is_empty() || is_in(&to, &folder) || !self.fits(&folder, &to) {
                    return None;
                }
                format!("rename|{folder}|{}", self.new_path_in(&to))
            }
            25 => format!("rename|{}|{}|replace", self.some_file()?, self.some_file()?),
            26 => {
                let (folder, to) = (self.some_folder(), self.empty_folder()?);
                if folder.is_empty() || is_in(&to, &folder) || !self.fits(&folder, &to) {
                    return None;
                }
                format!("rename|{folder}|{to}|replace")
            }
            _ => {
                let path = self.some_file()?;
                let name = ["user.a", "user.colour"][self.rng.below(2)];
                format!("unset|{path}|{name}")
            }
        })
    }

    /// A change that is refused.
    fn bad_change(&mut self) -> Option<String> {
        let names: Vec<&String> = self.model.names.keys().collect();
        let taken = names[self.rng.below(names.len())].clone();
        Some(match self.rng.below(12) {
            0 => format!("file|{taken}"),
            1 => format!("folder|{taken}"),
            2 => format!("remove|{}", self.new_path()),
            3 => format!("remove|{}", parent(&self.some_file()?)),
            4 => format!("link|/lost+found|{}", self.new_path()),
            // Over what is there, without being told to replace it.
            10 => format!("rename|/lost+found|{}", self.empty_folder()?),
            11 => {
                let (file, other) = (self.some_file()?, self.some_file()?);
                if self.model.names[&file] == self.model.names[&other] {
                    return None;
                }
                format!("rename|{file}|{other}")
            }
            // A file over a folder, and a folder over a file, over one that is
            // not empty, and into itself.
            5 => format!("rename|{}|/lost+found|replace", self.some_file()?),
            7 => format!("rename|/lost+found|{}|replace", self.some_file()?),
            8 => {
                let file = self.some_file()?;
                if parent(&file).is_empty() {
                    return None;
                }
                format!("rename|/lost+found|{}|replace", parent(&file))
            }
            9 => {
                let folder = self.some_folder();
                if folder.is_empty() {
                    return None;
                }
                let inside: Vec<&String> = self.model.folders.keys().filter(|p| is_in(p, &folder)).collect();
                let to = inside[self.rng.below(inside.len())].clone();
                format!("rename|{folder}|{to}/inside")
            }
            6 => format!("file|{}/..", self.some_folder()),
            _ => format!("set|{}|user.large|{}", self.some_file()?, "z".repeat(17_000)),
        })
    }

    /// Up to `most` changes, and a commit; or changes that come to nothing.
    pub fn batch(&mut self, most: usize) {
        // Between commits, contents go to the disk.
        if self.rng.below(2) == 0 {
            let most = [3000, 40_000, 600_000][self.rng.below(3)];
            let len = self.rng.below(most);
            let part = [700, 4096, 100_000][self.rng.below(3)];
            let line = format!("contents|{len}|{}|{part}", self.rng.below(256));
            self.model.change(&line);
            self.lines.push(line);
            self.ahead = true;
        }
        let mut before = self.model.clone();
        self.changes(most);
        if !self.ahead {
            // They are used up, even if the file is taken back.
            before.ahead.clear();
        }
        let ends = self.rng.below(8);
        if ends == 0 {
            self.lines.push("abort".into());
            self.model = before;
        } else if ends == 1
            && let Some(line) = self.bad_change()
        {
            self.lines.push(format!("!{line}"));
            self.model = before;
        } else {
            self.commit();
        }
    }

    pub fn commit(&mut self) {
        self.lines.push("commit".into());
        self.states.push(self.model.clone());
    }

    /// Up to `most` changes, which all work.
    pub fn changes(&mut self, most: usize) {
        let time = self.start + self.states.len() as u64 * 100;
        self.lines.push(format!("time|{time}"));
        self.model.now = time;
        // So that all fits in the journal, whatever is picked.
        let mut left = 400_000;
        for _ in 0..1 + self.rng.below(most) {
            let Some(line) = self.some_change() else { continue };
            if line.starts_with("write|") {
                let len: usize = line.split('|').nth(3).unwrap().parse().unwrap();
                if len > left {
                    continue;
                }
                left -= len;
            }
            self.model.change(&line);
            self.lines.push(line);
        }
    }

    pub fn args(&self) -> Vec<&str> {
        let lines = self.lines.iter().map(String::as_str);
        std::iter::once("change").chain(lines).collect()
    }
}

/// Options for `mke2fs`, and what a disk made with them can hold.
pub struct DiskKind {
    pub name: &'static str,
    pub args: Vec<&'static str>,
    attributes: usize,
    start: u64,
    /// The least megabytes that have room for its journal and some files.
    pub least: usize,
}

pub fn kinds() -> Vec<DiskKind> {
    let with = |rest: &[&'static str]| [&["-q", "-F", "-t", "ext4"], rest].concat();
    vec![
        DiskKind {
            name: "as the store's",
            args: MKE2FS_ARGS.to_vec(),
            attributes: 3500,
            // Past what 32 bits hold.
            start: 5_000_000_000,
            least: 64,
        },
        DiskKind {
            name: "1 KiB blocks and wide block groups",
            args: with(&["-b", "1024", "-O", "64bit,^metadata_csum"]),
            attributes: 800,
            start: 1_800_000_000,
            least: 16,
        },
        DiskKind {
            name: "small inodes and few features",
            args: with(&["-b", "1024", "-I", "128", "-O", "^64bit,^metadata_csum,^flex_bg"]),
            attributes: 700,
            start: 1_800_000_000,
            least: 16,
        },
        DiskKind {
            name: "2 KiB blocks",
            args: with(&["-b", "2048", "-O", "^64bit,^metadata_csum,^resize_inode"]),
            attributes: 1500,
            start: 1_800_000_000,
            least: 16,
        },
        // What `mke2fs` does unless it is told otherwise: checksums, and most
        // block groups without maps.
        DiskKind {
            name: "checksums and many block groups",
            args: with(&["-b", "1024"]),
            attributes: 800,
            start: 1_800_000_000,
            least: 32,
        },
        DiskKind {
            name: "checksums from a seed, half of them in small descriptors",
            args: with(&[
                "-b",
                "1024",
                "-O",
                "^64bit,^flex_bg,metadata_csum_seed,orphan_file",
            ]),
            attributes: 800,
            start: 1_800_000_000,
            least: 32,
        },
        DiskKind {
            name: "checksums in small inodes, and two copies of the superblock",
            args: with(&[
                "-b",
                "2048",
                "-I",
                "128",
                "-g",
                "8192",
                "-O",
                "sparse_super2,^resize_inode",
            ]),
            attributes: 1500,
            start: 1_800_000_000,
            least: 64,
        },
    ]
}

impl Judges {
    /// An empty disk of `megabytes`.
    pub fn empty(&self, args: &[&str], megabytes: usize) -> Arc<Vec<u8>> {
        let path = self.dir.join("empty.img");
        self.format(&path, args, vec![0; megabytes << 20])
    }

    /// `disk`, with a new file system over what it had.
    pub fn format(&self, path: &Path, args: &[&str], disk: Vec<u8>) -> Arc<Vec<u8>> {
        fs::write(path, disk).unwrap();
        tool(
            Command::new(&self.mke2fs)
                .args(args)
                .args(["-E", "nodiscard"])
                .arg(path),
            &[0],
        );
        Arc::new(fs::read(path).unwrap())
    }

    /// `disk` as `e2fsck` repairs it.
    pub fn repaired(&self, disk: &[u8]) -> Arc<Vec<u8>> {
        let path = self.dir.join("repaired.img");
        write_sparse(&path, disk);
        tool(Command::new(&self.e2fsck).arg("-fy").arg(&path), &[0, 1]);
        Arc::new(fs::read(&path).unwrap())
    }

    /// What `check` checked, after its recovery.
    pub fn checked(&self) -> Arc<Vec<u8>> {
        Arc::new(fs::read(self.dir.join("check.img")).unwrap())
    }
}

pub fn same(found: &[String], expected: &[String], what: &str) {
    for (a, b) in found.iter().zip(expected) {
        assert_eq!(a, b, "{what}");
    }
    assert_eq!(found.len(), expected.len(), "{what}");
}

/// Do `work` for each of 0 to `count`, on every core, each thread with
/// judges of its own.
pub fn in_threads(test: &str, count: usize, work: impl Fn(usize, &Judges) + Sync) {
    if judges(test).is_none() {
        return;
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for t in 0..threads {
            let (work, next) = (&work, &next);
            scope.spawn(move || {
                let judges = judges(&format!("{test}-{t}")).unwrap();
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= count {
                        break;
                    }
                    work(i, &judges);
                }
            });
        }
    });
}

/// Many changes picked at random, on disks of every kind.
#[test]
fn it_writes_what_it_is_told() {
    let kinds = kinds();
    in_threads("ext4-write", 32, |seed, judges| {
        let kind = &kinds[seed % kinds.len()];
        let what = format!("{}, seed {seed}", kind.name);
        let mut machine = Machine::on(&judges.empty(&kind.args, 64));
        let mut script = Script::new(seed as u64, kind);
        // The volume is opened anew a few times.
        for round in 0..4 {
            let what = format!("{what}, round {round}");
            script.clear();
            for _ in 0..12 {
                script.batch(12);
            }
            let result = run(&mut machine, &script.args(), &what);
            assert_eq!(result, Ok(()), "{what}\n{:#?}", script.lines);
            judges.check(&machine.data, false, &what);
            same(&walk(&machine.data, &what), &script.model.lines(), &what);
        }
    });
}

/// A crash after any write, with any of the writes since the last flush
/// lost, leaves a disk that `e2fsck` and the library recover to all of a
/// commit's changes, or none.
#[test]
fn a_crash_leaves_all_of_a_commit_or_none() {
    let kinds = kinds();
    in_threads("ext4-crash", 16, |seed, judges| {
        let kind = &kinds[seed % kinds.len()];
        let what = format!("{}, seed {seed}", kind.name);
        let empty = judges.empty(&kind.args, kind.least);
        let mut machine = Machine::on(&empty);
        let mut script = Script::new(1000 + seed as u64, kind);
        while script.states.len() < 5 {
            script.batch(8);
        }
        assert_eq!(run(&mut machine, &script.args(), &what), Ok(()), "{what}");
        let commits: Vec<usize> = machine
            .lines
            .iter()
            .filter(|(line, _)| line == "committed")
            .map(|l| l.1)
            .collect();
        let states: Vec<Vec<String>> = script.states.iter().map(Model::lines).collect();
        assert_eq!(commits.len() + 1, states.len());

        let mut rng = Rng(seed as u64 + 1);
        for (disk, at) in crashes(&empty, &machine.log, &mut rng) {
            let what = format!("{what}: a crash after {at} writes and flushes");
            // The commits done by then have to be there, and the one under
            // way may be.
            let done = commits.iter().filter(|&&end| end <= at).count();
            let allowed = &states[done..states.len().min(done + 2)];

            judges.check(&disk, true, &what);
            let theirs = walk(&judges.checked(), &what);
            not_read_half_done(&disk, &theirs, &what);
            assert!(
                allowed.contains(&theirs),
                "{what}: {theirs:#?}\nis none of {allowed:#?}"
            );

            let mut machine = Machine::on(&disk);
            assert_eq!(run(&mut machine, &["change"], &what), Ok(()), "{what}");
            let what = format!("{what}, recovered by the library");
            judges.check(&machine.data, false, &what);
            same(&walk(&machine.data, &what), &theirs, &what);

            // The recovery can be cut short, too.
            if rng.below(8) == 0 {
                for (disk, at) in crashes(&disk, &machine.log, &mut rng) {
                    let what = format!("{what}, which crashed after {at}");
                    judges.check(&disk, true, &what);
                    same(&walk(&judges.checked(), &what), &theirs, &what);
                    not_read_half_done(&disk, &theirs, &what);
                    let mut machine = Machine::on(&disk);
                    assert_eq!(run(&mut machine, &["change"], &what), Ok(()), "{what}");
                    judges.check(&machine.data, false, &what);
                    same(&walk(&machine.data, &what), &theirs, &what);
                }
            }
        }
    });
}

/// A disk can also tear the superblock, which has two sectors: only one of
/// them may be new, with a checksum that is not of both. (`e2fsck` uses a copy
/// of it then, so the library alone has to recover these.)
#[test]
fn a_crash_can_tear_the_superblock() {
    let mut kinds = kinds();
    // Without checksums, nothing in its second sector changes.
    kinds.retain(|kind| !kind.args.iter().any(|arg| arg.contains("^metadata_csum")));
    assert_eq!(kinds.len(), 4);
    in_threads("ext4-torn", 2 * kinds.len(), |seed, judges| {
        let kind = &kinds[seed % kinds.len()];
        let what = format!("{}, seed {seed}", kind.name);
        let empty = judges.empty(&kind.args, kind.least);
        let mut machine = Machine::on(&empty);
        let mut script = Script::new(3000 + seed as u64, kind);
        while script.states.len() < 4 || script.model.files.is_empty() {
            script.batch(8);
        }
        assert_eq!(run(&mut machine, &script.args(), &what), Ok(()), "{what}");
        let committed = machine.lines.iter().filter(|(line, _)| line == "committed");
        let commits: Vec<usize> = committed.map(|l| l.1).collect();
        let states: Vec<Vec<String>> = script.states.iter().map(Model::lines).collect();

        let recover = |disk: &Arc<Vec<u8>>, what: &str| {
            let mut machine = Machine::on(disk);
            assert_eq!(run(&mut machine, &["change"], what), Ok(()), "{what}");
            judges.check(&machine.data, false, what);
            let found = walk(&machine.data, what);
            not_read_half_done(disk, &found, what);
            (found, machine.log)
        };
        let all = torn(&empty, &machine.log);
        // A commit of nothing writes nothing.
        let changed = states.windows(2).filter(|two| two[0] != two[1]).count();
        assert!(changed > 0, "{what}: nothing changed");
        assert!(all.len() >= 2 * changed, "{what}: {} torn", all.len());
        for (disk, at) in all {
            let what = format!("{what}: torn by write {at}");
            let done = commits.iter().filter(|&&end| end <= at).count();
            let (found, log) = recover(&disk, &what);
            assert!(
                states[done..states.len().min(done + 2)].contains(&found),
                "{what}: {found:#?}"
            );
            // The recovery can tear it, too.
            for (disk, at) in torn(&disk, &log) {
                let what = format!("{what}, and again by {at}");
                same(&recover(&disk, &what).0, &found, &what);
            }
        }
    });
}

/// The disks that `log` leaves of `disk` if it stops at a write that changes
/// both sectors of the superblock, with only one of them written; and the
/// number of that write.
fn torn(disk: &Arc<Vec<u8>>, log: &[Op]) -> Vec<(Arc<Vec<u8>>, usize)> {
    let mut all = Vec::new();
    let mut now = disk.to_vec();
    for (i, op) in log.iter().enumerate() {
        let Op::Write(sector, data) = op else { continue };
        let start = *sector as usize * SECTOR_SIZE;
        let mut after = now.clone();
        after[start..start + data.len()].copy_from_slice(data);
        let halves = [2, 3].map(|s| s * SECTOR_SIZE..(s + 1) * SECTOR_SIZE);
        if halves.iter().all(|half| now[half.clone()] != after[half.clone()]) {
            for half in halves {
                let mut one = now.clone();
                one[half.clone()].copy_from_slice(&after[half]);
                all.push((Arc::new(one), i));
            }
        }
        now = after;
    }
    all
}

/// A disk whose journal has changes to finish cannot be opened to read only.
fn not_read_half_done(disk: &Arc<Vec<u8>>, whole: &[String], what: &str) {
    let mut machine = Machine::on(disk);
    if run(&mut machine, &["walk", "1000000000"], what).is_ok() {
        same(&walk(disk, what), whole, &format!("{what}, read as it is"));
    }
}

/// Two crashes, one after the other: the end of the first transaction, which
/// was never whole, must not be taken for the second's.
#[test]
fn a_crash_after_a_crash_brings_nothing_back() {
    let kind = &kinds()[1];
    let first = |kib: usize, seed: u8| format!("write|/a|0|{}|{seed}", kib * 1024);
    // What a commit writes until its first flush (with what opening the
    // volume wrote before), and until its second.
    let commit = |disk: &Arc<Vec<u8>>, line: &str| {
        let mut machine = Machine::on(disk);
        assert_eq!(run(&mut machine, &["change", line, "commit"], line), Ok(()));
        // A commit has four flushes, and nothing follows the last.
        let mut parts: Vec<&[Op]> = machine.log.split(|op| matches!(op, Op::Flush)).collect();
        let parts = parts.split_off(parts.len() - 4);
        let second = parts[0].to_vec();
        let before = machine.log.len() - parts.iter().map(|part| part.len() + 1).sum::<usize>();
        [machine.log[..before].to_vec(), second]
    };
    let write = |disk: &mut Arc<Vec<u8>>, ops: &[Op]| {
        for op in ops {
            let Op::Write(sector, data) = op else { continue };
            let at = *sector as usize * SECTOR_SIZE;
            Arc::make_mut(disk)[at..at + data.len()].copy_from_slice(data);
        }
    };
    in_threads("ext4-crashes", 24, |i, judges| {
        let mut machine = Machine::on(&judges.empty(&kind.args, kind.least));
        let args = ["change", "file|/a", &first(300, 1), "commit"];
        assert_eq!(run(&mut machine, &args, "a good disk"), Ok(()));
        let whole = walk(&machine.data, "a good disk");

        // One with several blocks of tags gets its end, but the journal does
        // not say that it has it.
        let mut disk = machine.data;
        let parts = commit(&disk, &first(300, 2));
        assert_eq!(parts[1].len(), 2, "the end, and the journal's first block");
        write(&mut disk, &parts[0]);
        write(&mut disk, &parts[1][..1]);
        // With the next one it is the other way round. One of these fills a
        // block of tags, so that the first's second follows.
        let parts = commit(&disk, &first(102 + i, 3));
        write(&mut disk, &parts[0]);
        write(&mut disk, &parts[1][1..]);

        let what = format!("{} KiB", 102 + i);
        judges.check(&disk, true, &what);
        same(&walk(&judges.checked(), &what), &whole, &what);
        let mut machine = Machine::on(&disk);
        assert_eq!(run(&mut machine, &["change"], &what), Ok(()));
        judges.check(&machine.data, false, &what);
        same(&walk(&machine.data, &what), &whole, &what);
    });
}

/// When the disk fails in the middle, nothing more is written, and opening
/// it again finds all of a commit, or none.
#[test]
fn a_failing_disk_stops_it() {
    let kinds = kinds();
    in_threads("ext4-failing", 32, |seed, judges| {
        let kind = &kinds[seed % kinds.len()];
        let what = format!("{}, seed {seed}", kind.name);
        let empty = judges.empty(&kind.args, kind.least);
        let mut script = Script::new(2000 + seed as u64, kind);
        while script.states.len() < 4 || script.model.files.is_empty() {
            script.batch(8);
        }
        let mut machine = Machine::on(&empty);
        assert_eq!(run(&mut machine, &script.args(), &what), Ok(()), "{what}");
        let fail_after = Rng(seed as u64 + 7).below(machine.log.len());

        let mut machine = Machine::on(&empty);
        machine.fail_after = Some(fail_after);
        assert_eq!(
            run(&mut machine, &script.args(), &what),
            Err("the disk failed".into()),
            "{what}"
        );
        assert_eq!(machine.log.len(), fail_after, "{what}");
        let done = machine
            .lines
            .iter()
            .filter(|(line, _)| line == "committed")
            .count();
        machine.fail_after = None;
        assert_eq!(run(&mut machine, &["change"], &what), Ok(()), "{what}");
        judges.check(&machine.data, false, &what);
        let found = walk(&machine.data, &what);
        let allowed = script.states[done..].iter().take(2);
        assert!(
            allowed.map(Model::lines).any(|state| state == found),
            "{what}: {found:#?}"
        );
    });
}

/// A full disk is an error that takes back only what did not fit, and what
/// is removed makes room again.
#[test]
fn it_fills_a_disk_and_frees_it() {
    let kinds = kinds();
    in_threads("ext4-full", kinds.len(), |i, judges| {
        let what = kinds[i].name;
        // What was there before must not matter.
        let path = judges.dir.join("full.img");
        let mut machine = Machine::on(&judges.format(&path, &kinds[i].args, vec![0xa5; 40 << 20]));
        let mut sizes = Vec::new();
        for _ in 0..2 {
            let args = [
                "change",
                "time|1800000000",
                "file|/a",
                "commit",
                "fill|/a",
                "file|/b",
                "commit",
            ];
            machine.lines.clear();
            assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}");
            assert!(
                machine.printed().contains(&"the disk is full".to_string()),
                "{what}"
            );
            judges.check(&machine.data, false, what);
            sizes.push(walk(&machine.data, what));
            let args = ["change", "remove|/a", "remove|/b", "commit"];
            assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}");
            judges.check(&machine.data, false, what);
            assert_eq!(walk(&machine.data, what), Vec::<String>::new(), "{what}");
        }
        assert_eq!(sizes[0], sizes[1], "{what}: some blocks were lost");
    });
}

/// Files that were being cut when the power failed get no longer than they
/// should be. (Linux does that too quickly to catch it, so `debugfs` makes
/// these.)
#[test]
fn it_goes_on_to_cut_files() {
    let kinds = kinds();
    in_threads("ext4-cut", kinds.len(), |i, judges| {
        let what = kinds[i].name;
        let mut machine = Machine::on(&judges.empty(&kinds[i].args, 64));
        let changes = [
            "change",
            "time|1800000000",
            "file|/a",
            "write|/a|0|300000|1",
            "file|/b",
            "scatter|/b|600|8192",
            "file|/c",
            "write|/c|0|10|2",
            "commit",
        ];
        assert_eq!(run(&mut machine, &changes, what), Ok(()), "{what}");
        let path = judges.dir.join("cut.img");
        fs::write(&path, &*machine.data).unwrap();
        let number = |name: &str| {
            let said = judges.debugfs(&path, &format!("stat {name}"));
            let words: Vec<&str> = said.split_whitespace().collect();
            assert_eq!(words[0], "Inode:", "{said}");
            words[1].to_string()
        };
        // Each has the next one where it would have the time of its removal.
        let (a, b, c) = (number("/a"), number("/b"), number("/c"));
        for command in [
            "set_inode_field /a size 5000".to_string(),
            format!("set_inode_field /a dtime @{b}"),
            "set_inode_field /b size 2000000".into(),
            format!("set_inode_field /b dtime @{c}"),
            format!("set_super_value last_orphan {a}"),
        ] {
            judges.debugfs(&path, &command);
        }
        let disk = Arc::new(fs::read(&path).unwrap());
        let mut machine = Machine::on(&disk);
        assert_eq!(run(&mut machine, &["change"], what), Ok(()), "{what}");
        judges.check(&machine.data, false, what);
        let mut b = vec![0; 2_000_000];
        for at in (0..600).map(|i| i * 8192).filter(|&at| at < 2_000_000) {
            b[at] = b'!';
        }
        let line = |name: &str, data: &[u8]| {
            format!(
                "/{name} File 420 0:0 1 1800000000 {} {:016x}",
                data.len(),
                sum(data)
            )
        };
        let wanted = [
            line("a", &bytes(300_000, 1)[..5000]),
            line("b", &b),
            line("c", &bytes(10, 2)),
        ];
        same(&walk(&machine.data, what), &wanted, what);
        same(&walk(&judges.repaired(&disk), what), &wanted, what);
        // What was past the end does not come back.
        let grow = ["change", "truncate|/a|300000", "commit"];
        assert_eq!(run(&mut machine, &grow, what), Ok(()), "{what}");
        let mut a = bytes(300_000, 1);
        a[5000..].fill(0);
        assert!(
            walk(&machine.data, what)[0].ends_with(&format!(" 300000 {:016x}", sum(&a))),
            "{what}"
        );
    });
}

/// Files in very many pieces, whose maps are two levels deep, and folders of
/// many files.
#[test]
fn it_writes_large_maps_and_folders() {
    let kinds = kinds();
    in_threads("ext4-large", kinds.len(), |i, judges| {
        let what = kinds[i].name;
        let mut machine = Machine::on(&judges.empty(&kinds[i].args, 64));
        let mut model = Model::new();
        let mut lines = vec![
            "time|1800000000".to_string(),
            "file|/many".into(),
            "folder|/folder".into(),
        ];
        // Blocks apart, then the ones between, some of them, then a cut.
        lines.push("scatter|/many|1500|8192".into());
        for i in 0..100 {
            lines.push(format!("write|/many|{}|5000|{i}", 60_000 + i * 81_920));
        }
        lines.push("truncate|/many|9000000".into());
        for line in &lines {
            model.change(line);
        }
        let mut args: Vec<&str> = lines.iter().map(String::as_str).collect();
        args.insert(0, "change");
        args.extend(["commit", "files|/folder|1200", "commit"]);
        for i in 0..1200 {
            model.change(&format!("file|/folder/a new file, number {i}"));
        }
        assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}");
        judges.check(&machine.data, false, what);
        same(&walk(&machine.data, what), &model.lines(), what);

        // All of it can go again.
        let mut lines = vec![
            "truncate|/many|100".to_string(),
            "commit".into(),
            "remove|/many".into(),
        ];
        lines.extend((0..1200).map(|i| format!("remove|/folder/a new file, number {i}")));
        lines.extend(["remove|/folder".to_string(), "commit".into()]);
        let args: Vec<&str> = std::iter::once("change")
            .chain(lines.iter().map(String::as_str))
            .collect();
        assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}");
        judges.check(&machine.data, false, what);
        assert_eq!(walk(&machine.data, what), Vec::<String>::new(), "{what}");
    });
}

/// Files that e2fsprogs wrote can change too, in a folder with an index of
/// its names, which stays right.
#[test]
fn it_changes_what_e2fsprogs_wrote() {
    let Some(judges) = judges("ext4-changed") else {
        return;
    };
    let tree = judges.dir.join("tree");
    let _ = fs::remove_dir_all(&tree);
    fs::create_dir_all(tree.join("folder")).unwrap();
    for i in 0..500 {
        fs::write(
            tree.join(format!("folder/a file with number {i}")),
            format!("{i}"),
        )
        .unwrap();
    }
    fs::write(tree.join("long"), bytes(300_000, 1)).unwrap();
    for kind in kinds() {
        let what = kind.name;
        let args = [&kind.args[..], &["-O", "dir_index"]].concat();
        let path = judges.disk_of(&tree, &args);
        // This makes the index.
        tool(Command::new(&judges.e2fsck).arg("-fyD").arg(&path), &[0, 1]);
        let mut machine = Machine::on(&Arc::new(fs::read(&path).unwrap()));
        let folder = "/folder/a file with number";
        // A folder that moves keeps its index.
        let there = ["change", "folder|/to", "rename|/folder|/to/folder", "commit"];
        let back = ["change", "rename|/to/folder|/folder", "remove|/to", "commit"];
        for moves in [there, back] {
            assert_eq!(run(&mut machine, &moves, what), Ok(()));
            judges.check(&machine.data, false, what);
        }
        let last = format!("remove|{folder} 499");
        assert_eq!(run(&mut machine, &["change", &last, "commit"], what), Ok(()));
        judges.check(&machine.data, false, what);
        let mut expected = walk(&machine.data, what);
        let mut changes = vec!["change".to_string(), "time|1800000000".into()];
        for i in (0..499).step_by(3) {
            changes.push(format!("remove|{folder} {i}"));
            expected.retain(|line| !line.starts_with(&format!("{folder} {i} ")));
        }
        for i in 500..700 {
            changes.push(format!("file|{folder} {i}"));
            expected.push(format!(
                "{folder} {i} File 420 0:0 1 1800000000 0 cbf29ce484222325"
            ));
        }
        changes.extend(["write|/long|100|5000|9".into(), "commit".into()]);
        let args: Vec<&str> = changes.iter().map(String::as_str).collect();
        assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}");
        judges.check(&machine.data, false, what);

        let mut long = bytes(300_000, 1);
        long[100..5100].copy_from_slice(&bytes(5000, 9));
        for line in &mut expected {
            // What changed has another time, and /long another sum.
            let mut words: Vec<String> = line.split(' ').map(String::from).collect();
            if words[0] == "/long" {
                words[7] = format!("{:016x}", sum(&long));
            }
            if words[0] == "/long" || line.starts_with("/folder Folder") {
                words[5] = "1800000000".into();
            }
            *line = words.join(" ");
        }
        expected.sort();
        same(&walk(&machine.data, what), &expected, what);
        assert!(judges.has_index(&machine.data, "/folder"), "{what}");
    }
}

/// Disks that it could damage, or that a crash could, are refused before
/// anything is written.
#[test]
fn it_refuses_what_it_cannot_write() {
    let Some(judges) = judges("ext4-write-refuse") else {
        return;
    };
    let refused = [
        (
            vec!["-O", "^has_journal"],
            "the file system has no journal, so a crash could damage it: it cannot be written to",
        ),
        (
            vec!["-O", "^metadata_csum,uninit_bg"],
            "the file system has features that cannot be written yet (00000010)",
        ),
    ];
    for (args, why) in refused {
        let args = [&["-q", "-F", "-t", "ext4", "-b", "1024"], &args[..]].concat();
        let mut machine = Machine::on(&judges.empty(&args, 64));
        assert_eq!(run(&mut machine, &["change"], why), Err(why.into()));
        assert!(machine.log.is_empty(), "{why}");
        assert_eq!(walk(&machine.data, why), Vec::<String>::new());
    }

    // One that has errors, as its superblock says.
    let plain = [&MKE2FS_ARGS[..], &["-O", "^metadata_csum"]].concat();
    let mut disk = judges.empty(&plain, 64);
    let state = 1024 + 0x3a;
    Arc::make_mut(&mut disk)[state] |= 2;
    let why = "the file system has errors to repair, with e2fsck, before it can be written to";
    let mut machine = Machine::on(&disk);
    assert_eq!(run(&mut machine, &["change"], why), Err(why.into()));
    assert!(machine.log.is_empty());
}

/// Changing a damaged disk gives errors, or changes it, but never stops the
/// program.
#[test]
fn damaged_disks_do_not_stop_its_changes() {
    let kinds = kinds();
    in_threads("ext4-damaged-write", 80, |seed, judges| {
        let kind = &kinds[seed % kinds.len()];
        let mut script = Script::new(3000 + (seed % 8) as u64, kind);
        while script.states.len() < 4 || script.model.files.is_empty() {
            script.batch(12);
        }
        let mut machine = Machine::on(&judges.empty(&kind.args, kind.least));
        assert_eq!(run(&mut machine, &script.args(), kind.name), Ok(()));
        // More of the same, noting what it reads.
        script.clear();
        while script.lines.len() < 30 {
            script.batch(12);
        }
        let good = machine.data.clone();
        assert_eq!(run(&mut machine, &script.args(), kind.name), Ok(()));
        let sectors: Vec<u64> = machine.reads.into_iter().collect();
        for round in 0..10 {
            let mut disk = good.clone();
            let mut rng = Rng((seed * 10 + round + 1) as u64);
            damage(&mut Arc::make_mut(&mut disk)[..], &sectors, &mut rng);
            let what = format!("{}, damage {seed}.{round}", kind.name);
            let _ = run(&mut Machine::on(&disk), &script.args(), &what);
        }
    });
}

/// Damage that random bytes hardly ever make, in the numbers that changes
/// work with.
#[test]
fn impossible_numbers_do_not_stop_its_changes() {
    let Some(judges) = judges("ext4-impossible") else {
        return;
    };
    let kind = &kinds()[1];
    let mut machine = Machine::on(&judges.empty(&kind.args, 16));
    let args = [
        "change",
        "folder|/f",
        "files|/f|25",
        "file|/a",
        "write|/a|0|5000|1",
        "commit",
    ];
    assert_eq!(run(&mut machine, &args, "a good disk"), Ok(()));
    let good = machine.data;
    let u32_at = |disk: &[u8], at: usize| u32::from_le_bytes(disk[at..at + 4].try_into().unwrap()) as usize;
    let change = |disk: Vec<u8>, line: &str| {
        run(
            &mut Machine::on(&Arc::new(disk)),
            &["change", line, "commit"],
            line,
        )
    };

    // Every group has as many free blocks as fit in the number for them.
    let mut disk = good.to_vec();
    for group in 0..2 {
        let at = 2048 + group * 64;
        disk[at + 0xc..at + 0xe].fill(0xff);
        disk[at + 0x2c..at + 0x2e].fill(0xff);
    }
    let why = "the file system is damaged: what it says is free is not";
    assert_eq!(change(disk, "remove|/a"), Err(why.into()));

    // The map of a group has to be made, of others that are not on the disk:
    // the last numbers there are, or below 0.
    for high in [0x7fff_ffffu32, 0xffff_ffff] {
        let free = "the file system is damaged: what it says is free is not";
        let inodes = "the file system is damaged: a block group's inodes are not on the disk";
        for (at, why) in [(0x20, free), (0x24, free), (0x28, inodes)] {
            let mut disk = good.to_vec();
            disk[2048 + 0x12] |= 2;
            let low = at - 0x20;
            disk[2048 + 64 + low..2048 + 64 + low + 4].fill(0xff);
            disk[2048 + 64 + at..2048 + 64 + at + 4].copy_from_slice(&high.to_le_bytes());
            assert_eq!(
                change(disk, "write|/a|5000|9000|1"),
                Err(why.into()),
                "{high:x} at {at:x}"
            );
        }
    }

    // A folder ends where no file can.
    let path = judges.dir.join("folder.img");
    fs::write(&path, &*good).unwrap();
    judges.debugfs(&path, &format!("set_inode_field /f size {}", 1u64 << 42));
    let result = change(fs::read(&path).unwrap(), &format!("file|/f/{}", "n".repeat(250)));
    assert!(
        result.as_ref().is_err_and(|e| e.contains("cannot have bytes at")),
        "{result:?}"
    );

    // The journal has the same blocks many times.
    let mut disk = good.to_vec();
    let journal = u32_at(&disk, 2048 + 8) * 1024 + 7 * 256 + 0x28;
    let node = 15_000;
    let header = |entries: u8, most: u8, depth: u8| [0x0a, 0xf3, entries, 0, most, 0, depth, 0, 0, 0, 0, 0];
    disk[journal..journal + 12].copy_from_slice(&header(1, 4, 1));
    disk[journal + 12..journal + 24].fill(0);
    disk[journal + 16..journal + 20].copy_from_slice(&(node as u32).to_le_bytes());
    disk[node * 1024..node * 1024 + 12].copy_from_slice(&header(80, 84, 0));
    for i in 0..80 {
        let at = node * 1024 + 12 + i * 12;
        disk[at..at + 4].copy_from_slice(&(i as u32 * 14_000).to_le_bytes());
        disk[at + 4..at + 8].copy_from_slice(&14_000u32.to_le_bytes());
        disk[at + 8..at + 12].copy_from_slice(&100u32.to_le_bytes());
    }
    let why = "the file system's journal is too large, or damaged";
    assert_eq!(change(disk, "remove|/a"), Err(why.into()));
}
