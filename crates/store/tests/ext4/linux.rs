//! Disks that Linux's own ext4 driver and the library take turns with: each
//! has to find all that the other wrote, and to be able to go on with it.
//!
//! Mounting them takes root. So each test runs itself again, as root and with
//! mounts of its own, which go when it ends, however it does.

use crate::common::{Judges, bytes, judges, sum, tools, write_sparse};
use crate::index::name;
use crate::machine::crashes;
use crate::read::{expected, make_tree};
use crate::write::{Model, Script, in_threads, kinds, same};
use crate::{Machine, Op, Rng, damage, read, run, tool, walk};
use rustix::fs::{
    AtFlags, CWD, Dev, FallocateFlags, FileType, Mode, Timespec, Timestamps, XattrFlags, fallocate,
    lgetxattr, llistxattr, lremovexattr, lsetxattr, mknodat, syncfs, utimensat,
};
use squire_store::MKE2FS_ARGS;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileExt, PermissionsExt, lchown};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// Set in the runs that are root.
const IS_ROOT: &str = "SQUIRE_TEST_IS_ROOT";

/// Do `work` as root, in a run of its own of the test `name`; or skip it,
/// where that or a mount does not work.
fn as_root(name: &str, work: impl Fn()) {
    if std::env::var_os(IS_ROOT).is_some() {
        work();
        return;
    }
    let folder = format!("ext4-linux-{name}");
    let packages = "e2fsprogs and util-linux";
    let Some(([mke2fs, unshare, _], dir)) = tools(&folder, packages, ["mke2fs", "unshare", "mount"]) else {
        return;
    };
    let required = std::env::var("SQUIRE_REQUIRE_JUDGES").as_deref() == Ok("1");
    let sudo = required && !rustix::process::geteuid().is_root();
    let command = || {
        // Nobody is asked for a password, or finds that the tests used sudo
        // without being told to.
        let mut command = Command::new(if sudo { "sudo" } else { "env" });
        if sudo {
            command.args(["-n", "env"]);
        }
        // Where the compiler keeps what it compiled of itself.
        if let Ok(kept) = std::env::var("SQUIRE_KEPT") {
            command.arg(format!("SQUIRE_KEPT={kept}"));
        }
        command.arg(format!("{IS_ROOT}=1"));
        command
            .arg("SQUIRE_REQUIRE_JUDGES=1")
            .arg(&unshare)
            .arg("--mount");
        command
    };
    let (disk, at) = (dir.join("try.img"), dir.join("try"));
    fs::create_dir_all(&at).unwrap();
    tool(Command::new(mke2fs).args(MKE2FS_ARGS).arg(&disk).arg("64M"), &[0]);
    let tried = command()
        .args(["mount", "-o", "loop"])
        .arg(&disk)
        .arg(&at)
        .output();
    let why = match tried {
        Ok(out) if out.status.success() => None,
        Ok(out) => Some(String::from_utf8_lossy(&out.stderr).into_owned()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(why) = why {
        assert!(!required, "Linux has to mount a disk here: {why}");
        eprintln!("skipping: Linux cannot mount a disk here: {why}");
        return;
    }
    let test = format!("linux::{name}");
    let ran = command()
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", &test, "--nocapture"])
        .output()
        .unwrap();
    // What root made only root can remove, also after a failure.
    let parent = dir.parent().unwrap();
    for entry in fs::read_dir(parent).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_str()
            .is_some_and(|n| n.starts_with(&folder))
        {
            tool(command().args(["rm", "-rf"]).arg(&path), &[0]);
        }
    }
    let said = String::from_utf8_lossy(&ran.stdout);
    assert!(
        ran.status.success() && said.contains("1 passed"),
        "{said}{}",
        String::from_utf8_lossy(&ran.stderr)
    );
}

impl Judges {
    /// Let Linux do `work` with `disk`, whose files are in the folder that
    /// `work` gets. Gives the disk after it.
    fn mounted<T>(&self, disk: &[u8], options: &str, work: impl FnOnce(&Path) -> T) -> (T, Arc<Vec<u8>>) {
        let (path, at) = (self.dir.join("mounted.img"), self.dir.join("mounted"));
        // A new file each time. Other programs, such as udev, can keep the last
        // mount's loop device open for a moment after it: a mount of the same
        // file would get that device, and with it what it still knows of the
        // last disk.
        let _ = fs::remove_file(&path);
        write_sparse(&path, disk);
        fs::create_dir_all(&at).unwrap();
        let options = format!("loop,errors=remount-ro{options}");
        tool(
            Command::new("mount").args(["-o", &options]).arg(&path).arg(&at),
            &[0],
        );
        let gave = work(&at);
        unmount(&at);
        (gave, Arc::new(fs::read(&path).unwrap()))
    }

    /// Fail unless Linux finds on `disk` what the library does, and
    /// `e2fsck` nothing wrong. Gives all of it.
    fn agree(&self, disk: &Arc<Vec<u8>>, what: &str) -> Vec<String> {
        self.check(disk, false, what);
        let (theirs, _) = self.mounted(disk, ",ro", seen);
        same(&walk(disk, what), &theirs, what);
        theirs
    }
}

/// Take the disk at `at` away. A tool that another thread starts has the files
/// that are open here, too, until it runs: the disk can be in use until then.
fn unmount(at: &Path) {
    for _ in 0..500 {
        let out = Command::new("umount").arg(at).output().unwrap();
        if out.status.success() {
            return;
        }
        let why = String::from_utf8_lossy(&out.stderr);
        assert!(why.contains("busy"), "{why}");
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{} stays in use", at.display());
}

/// What Linux finds in `at`, where a disk is mounted, as `walk` gives it.
fn seen(at: &Path) -> Vec<String> {
    let attributes = |name: &str| {
        let mut all: Vec<String> = attributes_of(&at.join(&name[1..]))
            .into_iter()
            .map(|(name, value)| {
                let value = if name.starts_with("system.posix_acl_") {
                    acl_on_disk(&value)
                } else {
                    value
                };
                let hex: String = value.iter().map(|b| format!("{b:02x}")).collect();
                format!(" {name}={hex}")
            })
            .collect();
        all.sort();
        all.concat()
    };
    let mut lines = Vec::new();
    expected(at, "", &attributes, &mut lines);
    lines.retain(|line| !line.starts_with("/lost+found "));
    lines.sort();
    lines
}

fn attributes_of(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut names = vec![0; 65536];
    let len = llistxattr(path, &mut names[..]).unwrap();
    let names = names[..len].split(|&b| b == 0).filter(|name| !name.is_empty());
    names
        .map(|name| {
            let name = String::from_utf8(name.to_vec()).unwrap();
            let mut value = vec![0; 65536];
            let len = lgetxattr(path, name.as_str(), &mut value[..]).unwrap();
            value.truncate(len);
            (name, value)
        })
        .collect()
}

/// An access control list, as Linux gives it to programs, in the shorter form
/// it has on the disk: only entries for one user (2) or group (8) say which.
fn acl_on_disk(list: &[u8]) -> Vec<u8> {
    let mut all = 1u32.to_le_bytes().to_vec();
    for entry in list[4..].chunks(8) {
        let has_id = matches!(entry[0], 2 | 8);
        all.extend(&entry[..if has_id { 8 } else { 4 }]);
    }
    all
}

/// A list, as Linux takes it from programs: the owner, user 1000, the group,
/// the most that these two get, and others.
fn acl() -> Vec<u8> {
    let mut list = 2u32.to_le_bytes().to_vec();
    let none = u32::MAX;
    for (kind, may, id) in [
        (1u16, 6u16, none),
        (2, 4, 1000),
        (4, 4, none),
        (0x10, 4, none),
        (0x20, 0, none),
    ] {
        list.extend(kind.to_le_bytes());
        list.extend(may.to_le_bytes());
        list.extend(id.to_le_bytes());
    }
    list
}

fn set_attribute(path: &Path, name: &str, value: &[u8]) {
    lsetxattr(path, name, value, XattrFlags::empty()).unwrap();
}

/// Say that what is at `path`, itself if it is a link, changed at `seconds`.
fn set_time(path: &Path, seconds: i64) {
    let time = Timespec {
        tv_sec: seconds,
        tv_nsec: 0,
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW).unwrap();
}

/// Let Linux make the change `line`, one of `program/changes.sq`, in `at`. It
/// has its own times.
fn change(at: &Path, line: &str) {
    let parts: Vec<&str> = line.split('|').collect();
    let number = |i: usize| parts[i].parse::<usize>().unwrap();
    let path_of = |i: usize| at.join(parts[i].strip_prefix('/').unwrap_or(""));
    let mode = |mode| fs::Permissions::from_mode(mode);
    let open = |path| File::options().write(true).open(path).unwrap();
    match parts[0] {
        "time" => {}
        "commit" => syncfs(File::open(at).unwrap()).unwrap(),
        "file" => File::create_new(path_of(1))
            .unwrap()
            .set_permissions(mode(0o644))
            .unwrap(),
        "folder" => {
            fs::create_dir(path_of(1)).unwrap();
            fs::set_permissions(path_of(1), mode(0o755)).unwrap();
        }
        "write" => {
            let data = bytes(number(3), number(4) as u8);
            let file = open(path_of(1));
            // Half of them in blocks that were set aside before.
            if !data.is_empty() && number(4) % 2 == 0 {
                let (start, len) = (number(2) as u64, data.len() as u64);
                fallocate(&file, FallocateFlags::KEEP_SIZE, start, len).unwrap();
            }
            file.write_all_at(&data, number(2) as u64).unwrap();
        }
        "scatter" => {
            let file = open(path_of(1));
            for i in 0..number(2) {
                file.write_all_at(b"!", (i * number(3)) as u64).unwrap();
            }
        }
        "magic" => open(path_of(1))
            .write_all_at(&[0xc0, 0x3b, 0x39, 0x98], 0)
            .unwrap(),
        "truncate" => open(path_of(1)).set_len(number(2) as u64).unwrap(),
        "remove" => {
            let path = path_of(1);
            if fs::symlink_metadata(&path).unwrap().is_dir() {
                fs::remove_dir(path).unwrap();
            } else {
                fs::remove_file(path).unwrap();
            }
        }
        "link" => fs::hard_link(path_of(1), path_of(2)).unwrap(),
        "rename" => fs::rename(path_of(1), path_of(2)).unwrap(),
        "set" => set_attribute(&path_of(1), parts[2], parts[3].as_bytes()),
        "unset" => {
            let path = path_of(1);
            if attributes_of(&path).iter().any(|(name, _)| name == parts[2]) {
                lremovexattr(path, parts[2]).unwrap();
            }
        }
        other => panic!("{other}"),
    }
}

/// Let Linux make the changes of `script`, with the times that `script` has
/// for them.
fn change_all(at: &Path, script: &Script) {
    for line in &script.lines {
        change(at, line);
    }
    let Model {
        names,
        files,
        folders,
        ..
    } = &script.model;
    for (path, id) in names {
        if path != "/lost+found" {
            let node = id.map_or_else(|| &folders[path], |id| &files[&id]);
            set_time(&at.join(&path[1..]), node.modified as i64);
        }
    }
}

/// Many changes picked at random, by each in turn.
#[test]
fn they_take_turns() {
    as_root("they_take_turns", || {
        let kinds = kinds();
        in_threads("ext4-linux-they_take_turns", 2 * kinds.len(), |seed, judges| {
            let kind = &kinds[seed % kinds.len()];
            let mut disk = judges.empty(&kind.args, 64);
            let mut script = Script::new(4000 + seed as u64, kind);
            for round in 0..3 {
                let what = format!("{}, seed {seed}, round {round}", kind.name);
                script.clear();
                for _ in 0..10 {
                    script.changes(12);
                    script.commit();
                }
                ((), disk) = judges.mounted(&disk, "", |at| change_all(at, &script));
                let by_linux = format!("{what}, by Linux");
                judges.check(&disk, false, &by_linux);
                same(&walk(&disk, &by_linux), &script.model.lines(), &by_linux);

                script.clear();
                for _ in 0..10 {
                    script.batch(12);
                }
                let mut machine = Machine::on(&disk);
                assert_eq!(run(&mut machine, &script.args(), &what), Ok(()), "{what}");
                disk = machine.data;
                judges.check(&disk, false, &what);
                let (found, _) = judges.mounted(&disk, ",ro", seen);
                same(&found, &script.model.lines(), &what);
            }
        });
    });
}

/// Files of every kind, in `at`, in all the ways that Linux has to make them.
fn make_all(at: &Path) {
    // Files, links, holes, and a folder with an index of its names.
    make_tree(&at.join("tree"));
    let many = at.join("tree/many");
    let name = |i: usize| many.join(format!("a file, number {i}"));
    for i in (0..5000).step_by(3) {
        fs::remove_file(name(i)).unwrap();
        if i % 2 == 0 {
            fs::rename(name(i + 1), many.join(format!("a new name of {i}"))).unwrap();
        }
    }
    // One whose first blocks have none any more.
    fs::create_dir(at.join("few")).unwrap();
    for i in 0..300 {
        File::create(at.join(format!("few/{i:0>255}"))).unwrap();
    }
    for i in 0..290 {
        fs::remove_file(at.join(format!("few/{i:0>255}"))).unwrap();
    }

    // Blocks that are set aside, in the middle and past the end, taken away,
    // zeroed, and taken out so that the rest moves up.
    let file = |name: &str| {
        let mut file = File::create_new(at.join(name)).unwrap();
        file.write_all(&bytes(400_000, 3)).unwrap();
        file.sync_all().unwrap();
        file
    };
    fallocate(file("set aside"), FallocateFlags::KEEP_SIZE, 300_000, 3_000_000).unwrap();
    let grown = file("grown");
    fallocate(&grown, FallocateFlags::empty(), 390_000, 1_000_000).unwrap();
    grown.write_all_at(b"in the middle", 700_000).unwrap();
    let punch = FallocateFlags::PUNCH_HOLE | FallocateFlags::KEEP_SIZE;
    fallocate(file("punched"), punch, 50_001, 100_000).unwrap();
    fallocate(file("zeroed"), FallocateFlags::ZERO_RANGE, 50_001, 100_000).unwrap();
    fallocate(file("collapsed"), FallocateFlags::COLLAPSE_RANGE, 65_536, 131_072).unwrap();
    fallocate(file("inserted"), FallocateFlags::INSERT_RANGE, 65_536, 131_072).unwrap();
    file("cut").set_len(5000).unwrap();
    file("cut and grown").set_len(5000).unwrap();
    File::options()
        .write(true)
        .open(at.join("cut and grown"))
        .unwrap()
        .set_len(50_000)
        .unwrap();

    // What is no file: a pipe, a socket and a device.
    let kinds = [
        ("pipe", FileType::Fifo),
        ("socket", FileType::Socket),
        ("device", FileType::CharacterDevice),
    ];
    for (name, kind) in kinds {
        mknodat(CWD, at.join(name), kind, Mode::RUSR, Dev::from(0x103u32)).unwrap();
    }
    // Numbers of more than 16 bits, and times before 1970.
    fs::write(at.join("theirs"), "of another").unwrap();
    lchown(at.join("theirs"), Some(100_000), Some(200_000)).unwrap();
    fs::write(at.join("old"), "").unwrap();
    set_time(&at.join("old"), -86_400);

    // Attributes: in the inode, in a block, and in one that files share.
    set_attribute(&at.join("old"), "user.small", b"in the inode");
    set_attribute(&at.join("old"), "user.empty", b"");
    set_attribute(&at.join("few"), "trusted.zone", b"user");
    set_attribute(&at.join("tree/link"), "trusted.link", b"on the link itself");
    set_attribute(&at.join("theirs"), "system.posix_acl_access", &acl());
    set_attribute(&at.join("few"), "system.posix_acl_default", &acl());
    for name in ["cut", "punched", "zeroed"] {
        set_attribute(&at.join(name), "user.shared", &[b'v'; 600]);
        set_attribute(&at.join(name), "security.more", b"and more");
    }
}

/// Changes to those files.
const CHANGES: [&str; 26] = [
    "write|/set aside|399000|5000|1",
    "write|/set aside|1000000|10|2",
    "write|/grown|800001|100000|3",
    "truncate|/grown|1200000",
    "write|/punched|60000|5000|4",
    "truncate|/punched|500000",
    "truncate|/zeroed|60000",
    "truncate|/zeroed|400000",
    "write|/collapsed|0|70000|6",
    "remove|/inserted",
    "write|/cut and grown|30000|100|7",
    "write|/tree/holes.bin|8000|100000|8",
    "truncate|/tree/holes.bin|3000001",
    "commit",
    "set|/cut|user.own|of its own",
    "remove|/punched",
    "set|/theirs|user.new|new",
    "unset|/old|user.small",
    "commit",
    "rename|/pipe|/tree/pipe",
    "remove|/socket",
    "rename|/tree/link|/few/link",
    "link|/device|/few/device",
    "remove|/tree/a/link-800",
    "rename|/few|/tree/many/few",
    "commit",
];

/// All that Linux can put on a disk is read, and can change as Linux would
/// change it.
#[test]
fn what_linux_makes_can_change() {
    as_root("what_linux_makes_can_change", || {
        let mut kinds = kinds();
        // These add nothing to what the others have.
        kinds.retain(|kind| !kind.args.contains(&"sparse_super2,^resize_inode"));
        in_threads(
            "ext4-linux-what_linux_makes_can_change",
            kinds.len(),
            |i, judges| {
                let what = kinds[i].name;
                let (_, disk) = judges.mounted(&judges.empty(&kinds[i].args, 64), "", make_all);
                judges.agree(&disk, what);

                let mut lines: Vec<String> = CHANGES.map(String::from).to_vec();
                for i in (2..5000).step_by(9) {
                    lines.push(format!("remove|/tree/many/a file, number {i}"));
                }
                for i in 0..300 {
                    lines.push(format!("file|/tree/many/another file, number {i}"));
                }
                lines.push("commit".into());
                let args: Vec<&str> = std::iter::once("change")
                    .chain(lines.iter().map(String::as_str))
                    .collect();
                let mut machine = Machine::on(&disk);
                assert_eq!(run(&mut machine, &args, what), Ok(()), "{what}");
                judges.agree(&machine.data, what);

                // Linux does the same to another copy, and goes on with this one.
                let all_at_once = |at: &Path| {
                    stop_time(at);
                    seen(at)
                };
                let (theirs, _) = judges.mounted(&disk, "", |at| {
                    lines.iter().for_each(|line| change(at, line));
                    all_at_once(at)
                });
                let (ours, disk) = judges.mounted(&machine.data, "", |at| {
                    let ours = all_at_once(at);
                    for i in 0..1000 {
                        fs::write(at.join(format!("tree/many/one more, number {i}")), "").unwrap();
                    }
                    fs::remove_dir_all(at.join("tree/a")).unwrap();
                    ours
                });
                same(&ours, &theirs, what);
                judges.agree(&disk, what);
            },
        );
    });
}

/// A folder of tens of thousands of names, whose index each uses and changes
/// after the other.
#[test]
fn they_share_the_index_of_a_large_folder() {
    as_root("they_share_the_index_of_a_large_folder", || {
        let options = [
            ["-b", "1024", "-O", "metadata_csum"],
            ["-b", "1024", "-O", "^metadata_csum"],
            ["-b", "1024", "-O", "large_dir"],
            ["-b", "4096", "-O", "metadata_csum"],
        ];
        in_threads(
            "ext4-linux-they_share_the_index_of_a_large_folder",
            options.len(),
            |i, judges| {
                let what = format!("{:?}", options[i]);
                let args = [&["-q", "-F", "-t", "ext4"], &options[i][..]].concat();
                // One file with all of the names, so that they fit on the disk.
                let add = |from: usize, to: usize| {
                    let mut lines = Vec::new();
                    for i in from..to {
                        lines.push(format!("link|/file|/f/{}", name(i)));
                        if i % 100 == 99 {
                            lines.push("commit".to_string());
                        }
                    }
                    lines
                };
                // Every third name goes, and some change.
                let thin = |from: usize, to: usize| {
                    let mut lines = Vec::new();
                    for i in (from..to).step_by(3) {
                        lines.push(format!("remove|/f/{}", name(i)));
                        lines.push(format!("rename|/f/{}|/f/new {i}", name(i + 1)));
                        if i % 100 == 0 {
                            lines.push("commit".to_string());
                        }
                    }
                    lines.push("commit".into());
                    lines
                };
                let by_library = |disk: &Arc<Vec<u8>>, lines: Vec<String>| {
                    let mut machine = Machine::on(disk);
                    let args: Vec<&str> = std::iter::once("change")
                        .chain(lines.iter().map(String::as_str))
                        .collect();
                    assert_eq!(run(&mut machine, &args, &what), Ok(()), "{what}");
                    assert!(judges.has_index(&machine.data, "/f"), "{what}");
                    machine.data
                };
                // Linux does without syncs: they take long.
                let by_linux = |disk: &Arc<Vec<u8>>, lines: Vec<String>| {
                    let make = |at: &Path| {
                        let lines = lines.iter().filter(|line| *line != "commit");
                        lines.for_each(|line| change(at, line));
                    };
                    let ((), disk) = judges.mounted(disk, "", make);
                    assert!(judges.has_index(&disk, "/f"), "{what}");
                    disk
                };
                let mut start = vec!["file|/file".to_string(), "folder|/f".into()];
                start.extend(add(0, 15_000));
                let mut disk = by_library(&judges.empty(&args, 64), start);
                judges.agree(&disk, &what);
                disk = by_linux(&disk, [thin(0, 9000), add(15_000, 30_000)].concat());
                disk = by_library(&disk, [thin(12_000, 27_000), add(30_000, 35_000)].concat());
                let found = judges.agree(&disk, &what);
                // Of the 24,000 names it went through, a third went.
                assert_eq!(found.len(), 2 + 35_000 - 8000, "{what}");
                disk = by_linux(&disk, thin(30_000, 33_000));
                judges.agree(&disk, &what);
            },
        );
    });
}

/// Give all in `at` the same time.
fn stop_time(at: &Path) {
    for entry in fs::read_dir(at).unwrap() {
        let path = entry.unwrap().path();
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            stop_time(&path);
        }
        set_time(&path, 0);
    }
}

/// Files far larger than the disk, with holes.
#[test]
fn files_can_be_larger_than_the_disk() {
    as_root("files_can_be_larger_than_the_disk", || {
        let judges = judges("ext4-linux-files_can_be_larger_than_the_disk").unwrap();
        let empty = judges.empty(&MKE2FS_ARGS, 64);
        // Past 2 GiB, past 4 GiB, and the last bytes that a file can have.
        let last = (1u64 << 44) - 4096 - 10_000;
        let places = [0, (2 << 30) - 100, (5 << 30) + 1, 3 << 40, last];
        let (_, disk) = judges.mounted(&empty, "", |at| {
            let file = File::create(at.join("vast")).unwrap();
            for (i, place) in places.into_iter().enumerate() {
                file.write_all_at(&bytes(10_000, i as u8), place).unwrap();
            }
        });
        judges.check(&disk, false, "by Linux");
        let found = |disk, place: u64| {
            let (lines, result) = read(disk, &["read", &place.to_string(), "12000", "vast"], "vast");
            assert_eq!(result, Ok(()));
            lines
        };
        let line = |data: &[u8]| vec![format!("{} {:016x}", data.len(), sum(data))];
        for (i, place) in places.into_iter().enumerate() {
            let mut data = bytes(10_000, i as u8);
            if place != last {
                data.resize(12_000, 0);
            }
            assert_eq!(found(&disk, place), line(&data), "at {place}");
        }

        let mut machine = Machine::on(&disk);
        let write_last = format!("write|/ours|{last}|10000|10");
        let changes = [
            "change",
            "write|/vast|4000000000000|10000|9",
            "file|/ours",
            &write_last,
            "commit",
            "truncate|/vast|3298534888000",
            "commit",
        ];
        assert_eq!(run(&mut machine, &changes, "vast"), Ok(()));
        judges.check(&machine.data, false, "by the library");
        judges.mounted(&machine.data, "", |at| {
            let part = |name: &str, place: u64| {
                let mut file = File::open(at.join(name)).unwrap();
                file.seek(SeekFrom::Start(place)).unwrap();
                let mut data = Vec::new();
                file.take(12_000).read_to_end(&mut data).unwrap();
                data
            };
            for (i, place) in places.into_iter().take(3).enumerate() {
                assert_eq!(
                    part("vast", place)[..10_000],
                    bytes(10_000, i as u8),
                    "at {place}"
                );
            }
            assert_eq!(fs::metadata(at.join("vast")).unwrap().len(), 3_298_534_888_000);
            assert_eq!(
                part("vast", 3 << 40),
                bytes(10_000, 3)[..3_298_534_888_000 - (3 << 40)]
            );
            assert_eq!(part("ours", last), bytes(10_000, 10));
            let full = File::options().write(true).open(at.join("ours")).unwrap();
            let refused = full.write_all_at(b"!", last + 10_000).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::FileTooLarge);
        });
    });
}

/// Where the superblock says that the journal has changes to replay.
const RECOVERS: (usize, u8) = (1024 + 0x60, 4);

/// Make a file or folder in `at` that has no name any more, but is there for as
/// long as it is open.
fn open_without_name(at: &Path, i: usize) -> File {
    let path = at.join("without a name");
    if i.is_multiple_of(8) {
        fs::create_dir(&path).unwrap();
        let folder = File::open(&path).unwrap();
        fs::remove_dir(&path).unwrap();
        return folder;
    }
    let file = File::create_new(&path).unwrap();
    // Some in many pieces, and some with a block of attributes.
    for piece in 0..[1, 3, 20][i % 3] {
        file.write_all_at(&bytes(5000, i as u8), piece * 40_000).unwrap();
    }
    if i % 4 == 1 {
        set_attribute(&path, "user.long", &[i as u8; 600]);
    }
    fs::remove_file(&path).unwrap();
    file
}

/// The disk as it is while Linux uses it has changes that are only in its
/// journal, as after a crash, and files that only programs that have them open
/// still know of. The library finishes the changes, and removes the files.
#[test]
fn it_finishes_the_journal_of_linux() {
    as_root("it_finishes_the_journal_of_linux", || {
        let kinds = kinds();
        in_threads(
            "ext4-linux-it_finishes_the_journal_of_linux",
            2 * kinds.len(),
            |seed, judges| {
                let kind = &kinds[seed % kinds.len()];
                let options = ["", ",data=journal"][seed / kinds.len()];
                let mut script = Script::new(5000 + seed as u64, kind);
                let empty = judges.empty(&kind.args, 64);
                let (copies, left) = judges.mounted(&empty, options, |at| {
                    let mut copies = Vec::new();
                    let mut open = Vec::new();
                    for _ in 0..4 {
                        script.clear();
                        for _ in 0..4 {
                            script.changes(10);
                            script.commit();
                        }
                        change_all(at, &script);
                        open.extend((0..40).map(|i| open_without_name(at, i)));
                        change(at, "commit");
                        let disk = fs::read(judges.dir.join("mounted.img")).unwrap();
                        copies.push((Arc::new(disk), script.model.lines()));
                    }
                    copies
                });
                let last = copies.len() - 1;
                // What Linux changed in the superblock, other than its copies,
                // is still known if the damage is elsewhere.
                let clean = judges.finds_superblock(&left, &format!("{}, seed {seed}", kind.name));
                same(
                    &walk(&clean, "after Linux"),
                    &walk(&left, "after Linux"),
                    "after Linux",
                );
                for (i, (disk, wanted)) in copies.into_iter().enumerate() {
                    let what = format!("{}, seed {seed}, copy {i}", kind.name);
                    assert!(
                        disk[RECOVERS.0] & RECOVERS.1 != 0,
                        "{what}: nothing is to be replayed"
                    );
                    same(&walk(&judges.repaired(&disk), &what), &wanted, &what);
                    let finish = |disk: &Arc<Vec<u8>>, what: &str| {
                        let mut machine = Machine::on(disk);
                        assert_eq!(run(&mut machine, &["change"], what), Ok(()), "{what}");
                        judges.check(&machine.data, false, what);
                        same(&walk(&machine.data, what), &wanted, what);
                        machine
                    };
                    let mended = judges.finds_superblock(&disk, &what);
                    same(&walk(&mended, &what), &wanted, &what);
                    let machine = finish(&disk, &what);
                    assert!(!machine.log.is_empty(), "{what}");

                    if i < last {
                        continue;
                    }
                    // That can be cut short, at any moment, or go wrong.
                    let mut rng = Rng(seed as u64 + 1);
                    for _ in 0..5 {
                        // All of the disks a crash can leave take too much
                        // memory.
                        let from = rng.below(machine.log.len());
                        let mut before = disk.clone();
                        for op in &machine.log[..from] {
                            op.apply(&mut before);
                        }
                        let is_flush = |op: &Op| matches!(op, Op::Flush);
                        let rest = &machine.log[from..];
                        let end = rest.iter().position(is_flush).unwrap();
                        for (disk, at) in crashes(&before, &rest[..end], &mut rng) {
                            let at = from + at;
                            finish(&disk, &format!("{what}, which crashed after {at}"));
                        }
                    }
                    let sectors: Vec<u64> = machine.reads.into_iter().collect();
                    for round in 0..10 {
                        let mut disk = disk.to_vec();
                        damage(&mut disk, &sectors, &mut rng);
                        let what = format!("{what}, damage {round}");
                        let _ = run(&mut Machine::on(&Arc::new(disk)), &["change"], &what);
                    }
                }
            },
        );
    });
}

/// After a crash of the library, Linux finds all of a commit's changes, or
/// none.
#[test]
fn linux_finishes_its_journal() {
    as_root("linux_finishes_its_journal", || {
        let kinds = kinds();
        in_threads(
            "ext4-linux-linux_finishes_its_journal",
            kinds.len(),
            |seed, judges| {
                let kind = &kinds[seed];
                let empty = judges.empty(&kind.args, kind.least);
                let mut machine = Machine::on(&empty);
                let mut script = Script::new(6000 + seed as u64, kind);
                while script.states.len() < 5 {
                    script.batch(8);
                }
                assert_eq!(run(&mut machine, &script.args(), kind.name), Ok(()));
                let committed = machine.lines.iter().filter(|(line, _)| line == "committed");
                let commits: Vec<usize> = committed.map(|l| l.1).collect();
                let states: Vec<Vec<String>> = script.states.iter().map(Model::lines).collect();
                let mut replayed = 0;
                for (disk, at) in crashes(&empty, &machine.log, &mut Rng(seed as u64 + 1)) {
                    let what = format!("{}: a crash after {at} writes and flushes", kind.name);
                    replayed += usize::from(disk[RECOVERS.0] & RECOVERS.1 != 0);
                    let (found, disk) = judges.mounted(&disk, "", seen);
                    let done = commits.iter().filter(|&&end| end <= at).count();
                    let allowed = &states[done..states.len().min(done + 2)];
                    assert!(
                        allowed.contains(&found),
                        "{what}: {found:#?}\nis none of {allowed:#?}"
                    );
                    judges.check(&disk, false, &what);
                }
                assert!(replayed > 0, "{}: no crash left anything to replay", kind.name);
            },
        );
    });
}
