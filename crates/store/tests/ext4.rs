//! `lib/ext4`, the ext4 library written in Squire, on disks made by
//! e2fsprogs and by this crate's store: it has to find everything that was
//! put on them, refuse disks it cannot read, and give errors, never trap,
//! on damaged ones.
//!
//! `reader`, a Squire program compiled here, prints what the library finds.
//! Needs e2fsprogs, as `judges.rs` does.

mod common;

use common::{DISK_MIB, Judges, bytes, judges, sum};
use squire_engine::Tier;
use squire_store::layout::{MKE2FS_ARGS, Version, blob_path};
use squire_store::{Disk, SECTOR_SIZE, Store, Zone};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use wasmtime::Engine;
use wasmtime::component::{Component, Linker, Val};

/// What the reader printed, a line each, and the error it ended with.
type Run = (Vec<String>, Result<(), String>);

/// The sectors the reader read.
type Reads = Arc<Mutex<BTreeSet<u64>>>;

/// More than any run here takes: running out is a loop without end.
const FUEL: u64 = 20_000_000_000;

fn reader() -> &'static (Engine, Component) {
    static READER: OnceLock<(Engine, Component)> = OnceLock::new();
    READER.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let source = lang::package::Source::load(&root.join("tests/reader")).unwrap();
        let wasm = lang::wit::component(source, &root.join("../../wit")).unwrap();
        // As on the device, plus fuel.
        let mut config = Tier::Optimized.config(None).unwrap();
        config.consume_fuel(true);
        let engine = Engine::new(&config).unwrap();
        let component = Component::new(&engine, wasm).unwrap();
        (engine, component)
    })
}

/// Run the reader on `disk` with `args`. Fails if it traps.
fn read(disk: &Arc<Vec<u8>>, args: &[&str], what: &str) -> Run {
    read_noting(disk, args, what, &Reads::default())
}

fn read_noting(disk: &Arc<Vec<u8>>, args: &[&str], what: &str, reads: &Reads) -> Run {
    let (engine, component) = reader();
    let mut linker = Linker::<Vec<String>>::new(engine);
    linker
        .instance("squire:console/console@0.1.0")
        .unwrap()
        .func_new("print", |mut store, _, params, _| {
            let Val::String(line) = &params[0] else {
                panic!("a string")
            };
            store.data_mut().push(line.clone());
            Ok(())
        })
        .unwrap();
    let mut device = linker.instance("squire:block/block-device@0.1.0").unwrap();
    let sectors = (disk.len() / SECTOR_SIZE) as u64;
    device
        .func_new("sectors", move |_, _, _, results| {
            results[0] = Val::Result(Ok(Some(Box::new(Val::U64(sectors)))));
            Ok(())
        })
        .unwrap();
    let (data, reads) = (disk.clone(), reads.clone());
    device
        .func_new("read", move |_, _, params, results| {
            let (Val::U64(sector), Val::U32(count)) = (&params[0], &params[1]) else {
                panic!("a sector and a count")
            };
            // The library has to check what it asks for, even when the
            // disk's structures say otherwise.
            assert!((1..=128).contains(count), "a read of {count} sectors");
            assert!(
                sector + u64::from(*count) <= sectors,
                "a read past the disk's end"
            );
            reads.lock().unwrap().extend(*sector..sector + u64::from(*count));
            let at = *sector as usize * SECTOR_SIZE;
            let part = &data[at..at + *count as usize * SECTOR_SIZE];
            let part = Val::List(part.iter().map(|&b| Val::U8(b)).collect());
            results[0] = Val::Result(Ok(Some(Box::new(part))));
            Ok(())
        })
        .unwrap();

    // It never writes.
    linker.define_unknown_imports_as_traps(component).unwrap();

    let mut store = wasmtime::Store::new(engine, Vec::new());
    store.set_fuel(FUEL).unwrap();
    // Nothing moves the engine's epoch on.
    store.set_epoch_deadline(1);
    let args = ["reader"].iter().chain(args);
    let args = Val::List(args.map(|a| Val::String(a.to_string())).collect());
    let mut out = [Val::Bool(false)];
    let run = async {
        let instance = linker.instantiate_async(&mut store, component).await?;
        let run = instance.get_func(&mut store, "run").expect("its run");
        run.call_async(&mut store, &[args], &mut out).await
    };
    if let Err(e) = ready(run) {
        panic!("{what}: the reader trapped: {e:?}\n{}", store.data().join("\n"));
    }
    let result = match &out[0] {
        Val::Result(Ok(_)) => Ok(()),
        Val::Result(Err(Some(e))) => match &**e {
            Val::String(e) => Err(e.clone()),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    };
    (store.into_data(), result)
}

/// What `future` gives: nothing here waits on anything outside, so polling
/// it again finishes it.
fn ready<T>(future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..1_000_000 {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
    }
    panic!("it waits")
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

/// Files of every kind the library reads, in the folder `dir`.
fn make_tree(dir: &Path) {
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

    // A folder of many blocks.
    fs::create_dir(dir.join("many")).unwrap();
    for i in 0..1500 {
        fs::write(dir.join(format!("many/a file, number {i}")), format!("{i}")).unwrap();
    }
}

/// The lines the reader should print for what is in `dir`, at `path`.
fn expected(dir: &Path, path: &str, attributes: &dyn Fn(&str) -> String, lines: &mut Vec<String>) {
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
    /// A disk that `mke2fs` with `args` makes of `tree`. What it does not write is not zeros, so that reading any of it shows.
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

    fn debugfs(&self, disk: &Path, command: &str) {
        let out = Command::new(&self.debugfs)
            .args(["-w", "-R", command])
            .arg(disk)
            .output()
            .unwrap();
        // It exits with 0 whatever happens, and says its version on stderr.
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(said.lines().count(), 1, "debugfs {command}: {said}");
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
        ("16 KiB blocks", with(&["-b", "16384", "-O", "^has_journal"])),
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

struct MemDisk(Rc<RefCell<Vec<u8>>>);

impl Disk for MemDisk {
    fn sectors(&self) -> u64 {
        (self.0.borrow().len() / SECTOR_SIZE) as u64
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let at = sector as usize * SECTOR_SIZE;
        buf.copy_from_slice(&self.0.borrow()[at..at + buf.len()]);
        Ok(())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        let at = sector as usize * SECTOR_SIZE;
        self.0.borrow_mut()[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// What today's store writes, in Rust: every blob, and a file's labels.
#[test]
fn it_reads_what_the_store_writes() {
    let Some(judges) = judges("ext4-store") else {
        return;
    };
    let data = Rc::new(RefCell::new(judges.mkfs()));
    let mut store = Store::open(Box::new(MemDisk(data.clone()))).unwrap();
    let user = store.zone(Zone::User).unwrap();
    let mut blobs = Vec::new();
    for i in 0..60 {
        let contents = bytes(i * i * 200 + i, i as u8);
        let folder = user.join(&format!("folder {}", i % 7)).unwrap();
        if i < 7 {
            store.create_folder(&folder).unwrap();
        }
        let file = folder.join(&format!("file {i}")).unwrap();
        store.write(&file, &contents).unwrap();
        blobs.push(contents);
    }
    drop(store);
    let disk = Arc::new(data.take());
    let lines = walk(&disk, "the store's disk");
    for contents in blobs {
        let (_, path) = blob_path(&Version::of(&contents).hash);
        let about = format!(" {} {:016x}", contents.len(), sum(&contents));
        let line = lines.iter().find(|l| l.starts_with(&format!("{path} File ")));
        let line = line.unwrap_or_else(|| panic!("no {path}"));
        assert!(line.ends_with(&about), "{line}");
    }
    let file = lines
        .iter()
        .find(|l| l.starts_with("/squire/zones/user/folder 3/file 59 "));
    // "private", in hex.
    let label = " user.squire.labels=70726976617465";
    assert!(file.is_some_and(|f| f.contains(label)), "{file:?}");
}

/// Disks it cannot read, and why it says so.
#[test]
fn it_refuses_what_it_cannot_read() {
    let Some(judges) = judges("ext4-refuse") else {
        return;
    };
    let good = judges.mkfs();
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
    // Squire's options give 32-byte group descriptors; these 64-byte ones.
    let path = judges.disk_of(&tree, &["-q", "-F", "-t", "ext4", "-b", "4096"]);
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
        vec!["-q", "-F", "-t", "ext4", "-b", "1024", "-O", "^has_journal"],
    ] {
        let path = judges.disk_of(&tree, &args);
        judges.debugfs(&path, "ea_set /small.txt user.kind short");
        let good = fs::read(&path).unwrap();
        // With none of the files' contents, it reads only structures.
        let reads = Reads::default();
        let undamaged = read_noting(&Arc::new(good.clone()), &["walk", "0"], "undamaged", &reads);
        assert_eq!(undamaged.1, Ok(()));
        let sectors: Vec<u64> = reads.lock().unwrap().iter().copied().collect();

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

/// How many damaged disks to read, of each kind.
const RUNS: usize = 300;

/// Xorshift: numbers that look random, the same every time.
struct Rng(u64);

impl Rng {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % end as u64) as usize
    }
}
