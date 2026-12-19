//! The store, judged by `e2fsck` (e2fsprogs): every disk the store writes
//! has to pass `e2fsck -fn`, and so does every disk a crash could leave
//! behind, once its journal is recovered, as Linux's dm-log-writes tests
//! do. And the store itself has to find every change it committed, and
//! none it did not finish.
//!
//! Needs `mke2fs` and `e2fsck`: on Debian and Ubuntu they come with
//! e2fsprogs, on macOS from Homebrew (`brew install e2fsprogs`). Without
//! them the tests are skipped, unless `SQUIRE_REQUIRE_JUDGES=1` (as in CI).

use squire_store::layout::MKE2FS_ARGS;
use squire_store::{Disk, Entry, Kind, Place, SECTOR_SIZE, Store, Zone};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

/// The disks the tests make: small, so that `e2fsck` is quick.
const DISK_MIB: usize = 64;

/// What a crash test replays: every write and flush.
#[derive(Clone)]
enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

/// A disk in memory that logs what is written to it.
struct MemDisk {
    data: Rc<RefCell<Vec<u8>>>,
    log: Rc<RefCell<Vec<Op>>>,
    /// How many more writes and flushes succeed, if not all.
    fail_after: Rc<Cell<Option<usize>>>,
}

impl MemDisk {
    fn fail(&self) -> Result<(), String> {
        match self.fail_after.get() {
            Some(0) => Err("the disk failed".into()),
            Some(n) => {
                self.fail_after.set(Some(n - 1));
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl Disk for MemDisk {
    fn sectors(&self) -> u64 {
        (self.data.borrow().len() / SECTOR_SIZE) as u64
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let at = sector as usize * SECTOR_SIZE;
        buf.copy_from_slice(&self.data.borrow()[at..at + buf.len()]);
        Ok(())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        self.fail()?;
        let at = sector as usize * SECTOR_SIZE;
        self.data.borrow_mut()[at..at + data.len()].copy_from_slice(data);
        // One write per 4 KiB block, as a disk may tear a longer write
        // there.
        let mut log = self.log.borrow_mut();
        for (i, block) in data.chunks(4096).enumerate() {
            log.push(Op::Write(
                sector + (i * 4096 / SECTOR_SIZE) as u64,
                block.to_vec(),
            ));
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.fail()?;
        self.log.borrow_mut().push(Op::Flush);
        Ok(())
    }
}

struct Judges {
    mke2fs: PathBuf,
    e2fsck: PathBuf,
    dir: PathBuf,
}

/// Find e2fsprogs, or skip (`None`).
fn judges(test: &str) -> Option<Judges> {
    let find = |name: &str| {
        let path = std::env::var("PATH").unwrap_or_default();
        std::env::split_paths(&path)
            .chain(
                [
                    "/sbin",
                    "/usr/sbin",
                    "/opt/homebrew/opt/e2fsprogs/sbin",
                    "/usr/local/opt/e2fsprogs/sbin",
                ]
                .map(PathBuf::from),
            )
            .map(|dir| dir.join(name))
            .find(|p| p.is_file())
    };
    match (find("mke2fs"), find("e2fsck")) {
        (Some(mke2fs), Some(e2fsck)) => {
            let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
            std::fs::create_dir_all(&dir).unwrap();
            Some(Judges { mke2fs, e2fsck, dir })
        }
        _ if std::env::var("SQUIRE_REQUIRE_JUDGES").as_deref() == Ok("1") => {
            panic!("mke2fs and e2fsck are needed (e2fsprogs)")
        }
        _ => {
            eprintln!("skipping: mke2fs and e2fsck not found (install e2fsprogs)");
            None
        }
    }
}

impl Judges {
    /// A fresh disk, as `squire-mkimage` makes them (but empty).
    fn mkfs(&self) -> Vec<u8> {
        let path = self.dir.join("fresh.img");
        let _ = std::fs::remove_file(&path);
        let status = Command::new(&self.mke2fs)
            .args(MKE2FS_ARGS)
            .arg(&path)
            .arg(format!("{DISK_MIB}M"))
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::read(&path).unwrap()
    }

    /// Run `e2fsck -fn` on `image`, and fail with its output unless it
    /// finds nothing wrong. First, if `recover`, let it recover the journal
    /// as Linux would on mount.
    fn check(&self, image: &[u8], recover: bool, what: &str) {
        let path = self.dir.join("check.img");
        std::fs::write(&path, image).unwrap();
        if recover {
            let out = Command::new(&self.e2fsck)
                .args(["-y", "-E", "journal_only"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                out.status.code().is_some_and(|c| c <= 1),
                "{what}: e2fsck could not recover the journal:\n{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let out = Command::new(&self.e2fsck).arg("-fn").arg(&path).output().unwrap();
        assert!(
            out.status.success(),
            "{what}: e2fsck -fn found problems:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

fn open(data: &Rc<RefCell<Vec<u8>>>, log: &Rc<RefCell<Vec<Op>>>) -> Store {
    open_failing(data, log, &Rc::default())
}

fn open_failing(
    data: &Rc<RefCell<Vec<u8>>>,
    log: &Rc<RefCell<Vec<Op>>>,
    fail_after: &Rc<Cell<Option<usize>>>,
) -> Store {
    Store::open(Box::new(MemDisk {
        data: data.clone(),
        log: log.clone(),
        fail_after: fail_after.clone(),
    }))
    .unwrap()
}

/// Everything in the store: each file and folder by path, a file with its
/// contents (every version, checked against its hash) and labels; and the
/// compile cache's entries.
fn snapshot(store: &mut Store) -> Vec<String> {
    let mut out = Vec::new();
    for zone in [Zone::System, Zone::User, Zone::App("notes".into())] {
        let place = store.zone(zone).unwrap();
        walk(store, &place, "", &mut out);
    }
    for key in [KEY_A, KEY_B] {
        if let Some(data) = store.cache_get(key).unwrap() {
            out.push(format!("cache {key}: {} bytes, sum {}", data.len(), sum(&data)));
        }
    }
    out
}

fn walk(store: &mut Store, dir: &Place, prefix: &str, out: &mut Vec<String>) {
    for Entry { name, kind } in store.list(dir).unwrap() {
        let place = dir.join(&name).unwrap();
        let path = format!("{prefix}{}/{name}", dir.name());
        match kind {
            Kind::Folder => {
                out.push(format!("{path}/"));
                walk(store, &place, &format!("{prefix}{}/", dir.name()), out);
            }
            Kind::File { size, versions } => {
                let mut line = format!(
                    "{path}: {size} bytes, {versions} versions, labels {:?}",
                    store.labels(&place).unwrap()
                );
                for v in 1..=versions {
                    let data = store.read(&place, Some(v)).unwrap();
                    line += &format!(", v{v} sum {}", sum(&data));
                }
                assert_eq!(store.read(&place, None).unwrap().len() as u64, size);
                out.push(line);
            }
        }
    }
}

fn sum(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

const KEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_B: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Bytes that are not all alike, `len` of them, different for each `seed`.
fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + i / 4096) as u8) ^ seed).collect()
}

/// What the tests do with a store: every kind of change, with small and
/// big files (bigger than one transaction can hold).
fn workload(store: &mut Store, mut after_each: impl FnMut(&mut Store)) {
    let user = store.zone(Zone::User).unwrap();
    let docs = user.join("Documents").unwrap();
    store.create_folder(&docs).unwrap();
    after_each(store);
    let note = docs.join("note.txt").unwrap();
    store.write(&note, b"first draft").unwrap();
    after_each(store);
    store
        .write(&note, b"second draft, longer than the first")
        .unwrap();
    after_each(store);
    let big = user.join("big.bin").unwrap();
    store.write(&big, &bytes(5 << 20, 1)).unwrap();
    after_each(store);
    store.revert(&note, 1).unwrap();
    after_each(store);
    // The same contents again: the blob is there already.
    let copy = docs.join("copy.txt").unwrap();
    store.write(&copy, b"first draft").unwrap();
    after_each(store);
    store.rename(&copy, &user.join("moved.txt").unwrap()).unwrap();
    after_each(store);
    let photos = user.join("Photos").unwrap();
    store.create_folder(&photos).unwrap();
    after_each(store);
    for i in 0..8 {
        store
            .write(
                &photos.join(&format!("photo-{i:02}.jpg")).unwrap(),
                &bytes(3000 + i * 1000, i as u8),
            )
            .unwrap();
        after_each(store);
    }
    for i in (0..8).step_by(3) {
        store
            .remove(&photos.join(&format!("photo-{i:02}.jpg")).unwrap())
            .unwrap();
        after_each(store);
    }
    let empty = user.join("Empty").unwrap();
    store.create_folder(&empty).unwrap();
    after_each(store);
    store.remove(&empty).unwrap();
    after_each(store);
    let app = store.zone(Zone::App("notes".into())).unwrap();
    store
        .write(&app.join("settings").unwrap(), b"theme=dark")
        .unwrap();
    after_each(store);
    store.cache_put(KEY_A, &bytes(2 << 20, 7)).unwrap();
    after_each(store);
    store.cache_put(KEY_A, &bytes(3 << 20, 8)).unwrap();
    after_each(store);
    store.cache_put(KEY_B, b"small").unwrap();
    after_each(store);
    let system = store.zone(Zone::System).unwrap();
    store.write(&system.join("grants").unwrap(), b"none yet").unwrap();
    after_each(store);
}

#[test]
fn what_the_store_writes_passes_e2fsck_and_reads_back() {
    let Some(judges) = judges("round-trip") else {
        return;
    };
    let data = Rc::new(RefCell::new(judges.mkfs()));
    let log = Rc::default();
    let mut store = open(&data, &log);
    let mut snapshots = Vec::new();
    workload(&mut store, |s| snapshots.push(snapshot(s)));
    let last = snapshots.last().unwrap().clone();
    drop(store);
    judges.check(&data.borrow(), false, "after the workload");
    // Everything is there after opening it again.
    let mut store = open(&data, &log);
    assert_eq!(store.replayed(), 0);
    assert_eq!(snapshot(&mut store), last);
    let note = store
        .zone(Zone::User)
        .unwrap()
        .join("Documents/note.txt")
        .unwrap();
    assert_eq!(store.read(&note, None).unwrap(), b"first draft");
    assert_eq!(store.versions(&note).unwrap().len(), 3);
    assert_eq!(store.labels(&note).unwrap(), ["private"]);
    assert_eq!(store.cache_get(KEY_B).unwrap().unwrap(), b"small");
    assert_eq!(store.cache_get(&"f".repeat(64)).unwrap(), None);
    std::fs::write(judges.dir.join("final.img"), &*data.borrow()).unwrap();
}

#[test]
fn places_never_lead_out_of_their_zone() {
    let Some(judges) = judges("places") else { return };
    let data = Rc::new(RefCell::new(judges.mkfs()));
    let mut store = open(&data, &Rc::default());
    let user = store.zone(Zone::User).unwrap();
    for bad in ["..", "../system", "a/../../x", "/squire", "", "a//b", "./a"] {
        assert!(user.join(bad).is_err(), "{bad:?}");
    }
    assert_eq!(user.join("a/b/c.txt").unwrap().name(), "c.txt");
    assert!(store.zone(Zone::App("../user".into())).is_err());
    // An app's name goes into its zone's labels, one per line.
    for bad in ["notes\nsystem", "a:b", "tab\there"] {
        assert!(store.zone(Zone::App(bad.into())).is_err(), "{bad:?}");
    }
    // Errors leave the store as it was.
    let missing = user.join("no/such/folder/file").unwrap();
    assert!(store.write(&missing, b"x").is_err());
    assert!(store.create_folder(&user.join("a/b").unwrap()).is_err());
    let folder = user.join("folder").unwrap();
    store.create_folder(&folder).unwrap();
    store.write(&folder.join("x").unwrap(), b"x").unwrap();
    assert!(store.remove(&folder).is_err(), "not empty");
    assert!(store.read(&folder, None).is_err());
    assert!(store.create_folder(&folder).is_err());
    assert!(store.rename(&folder, &user.join("other").unwrap()).is_err());
    drop(store);
    judges.check(&data.borrow(), false, "after errors");
}

/// Every disk a crash could leave: the writes up to each flush, and some
/// of the writes after it (a disk may write them in any order until the
/// next flush).
#[test]
fn every_crash_recovers_to_a_whole_change() {
    let Some(judges) = judges("crash") else { return };
    let base = judges.mkfs();
    // Open once, so the store's folders exist before the log starts.
    let data = Rc::new(RefCell::new(base));
    drop(open(&data, &Rc::default()));
    let base = data.borrow().clone();
    let log: Rc<RefCell<Vec<Op>>> = Rc::default();
    let mut store = open(&data, &log);
    // Where the log was after each change, and what the store held then.
    let mut ends = vec![(0, snapshot(&mut store))];
    workload(&mut store, |s| {
        let end = log.borrow().len();
        ends.push((end, snapshot(s)));
    });
    drop(store);
    let log = log.borrow().clone();
    let flushes: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, op)| matches!(op, Op::Flush))
        .map(|(i, _)| i)
        .collect();
    eprintln!(
        "{} writes and {} flushes to replay",
        log.len() - flushes.len(),
        flushes.len()
    );

    // Every crash image to check: the writes before an epoch, and which
    // of the epoch's writes landed.
    let mut rng = 0x2545f4914f6cdd1du64;
    let mut crashes: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    let mut epoch_start = 0;
    for &flush in &flushes {
        // The writes since the last flush, as variants: none, all, and a
        // random subset.
        let epoch: Vec<usize> = (epoch_start..flush).collect();
        crashes.push((epoch_start, epoch.len(), Vec::new()));
        crashes.push((epoch_start, epoch.len(), epoch.clone()));
        if epoch.len() > 1 {
            let subset = epoch
                .iter()
                .copied()
                .filter(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    rng & 1 == 0
                })
                .collect();
            crashes.push((epoch_start, epoch.len(), subset));
        }
        epoch_start = flush + 1;
    }
    let checked = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let (log, base, ends) = (&log, &base, &ends);
    std::thread::scope(|scope| {
        for t in 0..threads {
            let crashes = &crashes;
            let judges = Judges {
                dir: judges.dir.join(format!("thread-{t}")),
                mke2fs: judges.mke2fs.clone(),
                e2fsck: judges.e2fsck.clone(),
            };
            let checked = &checked;
            scope.spawn(move || {
                std::fs::create_dir_all(&judges.dir).unwrap();
                for (epoch_start, epoch_len, applied) in crashes.iter().skip(t).step_by(threads) {
                    let epoch_start = *epoch_start;
                    let mut image = base.clone();
                    let ops = log[..epoch_start].iter().chain(applied.iter().map(|&i| &log[i]));
                    for op in ops {
                        if let Op::Write(sector, bytes) = op {
                            let at = *sector as usize * SECTOR_SIZE;
                            image[at..at + bytes.len()].copy_from_slice(bytes);
                        }
                    }
                    let what = format!(
                        "a crash after write {epoch_start} of {} ({} of the {epoch_len} writes after it)",
                        log.len(),
                        applied.len()
                    );
                    judges.check(&image, true, &what);
                    // The store recovers it too, to the state after some
                    // whole change: at least every change that finished
                    // before the crash.
                    let data = Rc::new(RefCell::new(image));
                    let mut store = open(&data, &Rc::default());
                    let state = snapshot(&mut store);
                    let finished = ends.iter().rposition(|(end, _)| *end <= epoch_start).unwrap();
                    assert!(
                        ends[finished..].iter().any(|(_, s)| *s == state),
                        "{what}: the store recovered to a state no change left:\n{state:#?}"
                    );
                    drop(store);
                    judges.check(
                        &data.borrow(),
                        false,
                        &format!("{what}, after the store recovered it"),
                    );
                    checked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    let checked = checked.into_inner();
    eprintln!("{checked} crash images recovered");
}

/// A disk that fails partway through a change, at every point it can: once
/// the disk works again, the store goes on (replaying its journal if the
/// failure left a commit half done) and the file system stays whole.
#[test]
fn a_failed_write_heals_once_the_disk_works() {
    let Some(judges) = judges("failures") else { return };
    let base = Rc::new(RefCell::new(judges.mkfs()));
    let note;
    {
        let mut store = open(&base, &Rc::default());
        note = store.zone(Zone::User).unwrap().join("note.txt").unwrap();
        store.write(&note, b"before").unwrap();
    }
    let after = bytes(100_000, 3);
    // How many failures left a commit for the store to finish.
    let mut replays = 0;
    for n in 0.. {
        let data = Rc::new(RefCell::new(base.borrow().clone()));
        let fail_after = Rc::new(Cell::new(None));
        let mut store = open_failing(&data, &Rc::default(), &fail_after);
        fail_after.set(Some(n));
        let first = store.write(&note, &after);
        if first.is_ok() {
            assert!(n > 3, "the change needs more than {n} writes");
            assert!(replays > 0, "no failure left a commit to finish");
            eprintln!("{n} failures, {replays} replayed");
            break;
        }
        fail_after.set(None);
        // The store heals itself (replaying the journal) once the disk
        // works again.
        store.write(&note, b"more").unwrap();
        replays += usize::from(store.replayed() > 0);
        assert_eq!(store.read(&note, None).unwrap(), b"more");
        judges.check(
            &data.borrow(),
            false,
            &format!("healed after failing after {n} writes"),
        );
        drop(store);
        let mut store = open(&data, &Rc::default());
        assert_eq!(store.read(&note, None).unwrap(), b"more");
        store.write(&note, b"again").unwrap();
        drop(store);
        judges.check(&data.borrow(), false, &format!("failing after {n} writes"));
    }
}

/// The compile cache stays under a quarter of the disk, keeping the entry
/// just put.
#[test]
fn the_compile_cache_stays_small() {
    let Some(judges) = judges("cache-limit") else {
        return;
    };
    let data = Rc::new(RefCell::new(judges.mkfs()));
    let mut store = open(&data, &Rc::default());
    let keys: Vec<String> = (0..6u8).map(|i| format!("{i:x}").repeat(64)).collect();
    for (i, key) in keys.iter().enumerate() {
        store.cache_put(key, &bytes(5 << 20, i as u8)).unwrap();
        assert_eq!(store.cache_get(key).unwrap().unwrap().len(), 5 << 20);
        let kept = keys
            .iter()
            .filter(|k| store.cache_get(k).unwrap().is_some())
            .count();
        assert!(kept * 5 <= DISK_MIB / 4, "{kept} entries of 5 MiB kept");
    }
    drop(store);
    judges.check(&data.borrow(), false, "after pruning the cache");
}

#[test]
fn labels_come_from_folders_and_writers_and_only_grow() {
    let Some(judges) = judges("labels") else { return };
    let data = Rc::new(RefCell::new(judges.mkfs()));
    let mut store = open(&data, &Rc::default());
    let user = store.zone(Zone::User).unwrap();
    let contacts = user.join("Contacts").unwrap();
    store.create_folder(&contacts).unwrap();
    // A folder has no labels until it is given some.
    assert_eq!(store.labels(&contacts).unwrap(), Vec::<String>::new());
    let labels = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    assert_eq!(
        store.add_labels(&contacts, &labels(&["user:contacts"])).unwrap(),
        ["user:contacts"]
    );
    // A file made in it, or in a folder in it, gets the folder's labels
    // in place of the zone's.
    let ada = contacts.join("ada").unwrap();
    store.write(&ada, b"ada@example.com").unwrap();
    assert_eq!(store.labels(&ada).unwrap(), ["user:contacts"]);
    let work = contacts.join("work").unwrap();
    store.create_folder(&work).unwrap();
    let bob = work.join("bob").unwrap();
    store.create_file(&bob).unwrap();
    assert_eq!(store.labels(&bob).unwrap(), ["user:contacts"]);
    // Elsewhere, the zone's.
    let note = user.join("note").unwrap();
    store.write(&note, b"hi").unwrap();
    assert_eq!(store.labels(&note).unwrap(), ["private"]);
    // A writer's labels stay with the file.
    store
        .write_labeled(&note, b"hi ada", &labels(&["user:contacts"]))
        .unwrap();
    assert_eq!(store.labels(&note).unwrap(), ["private", "user:contacts"]);
    store.write(&note, b"hi again").unwrap();
    assert_eq!(store.labels(&note).unwrap(), ["private", "user:contacts"]);
    let fresh = user.join("fresh").unwrap();
    store
        .create_labeled_file(&fresh, &labels(&["user:health"]))
        .unwrap();
    assert_eq!(store.labels(&fresh).unwrap(), ["private", "user:health"]);
    // Only labels.
    for bad in ["Upper", "two words", "", "*", "a\nb"] {
        assert!(store.add_labels(&note, &labels(&[bad])).is_err(), "{bad:?}");
        assert!(
            store.write_labeled(&note, b"x", &labels(&[bad])).is_err(),
            "{bad:?}"
        );
    }
    assert_eq!(store.read(&note, None).unwrap(), b"hi again");
    assert!(store.labels(&user.join("missing").unwrap()).is_err());
    drop(store);
    judges.check(&data.borrow(), false, "after labeling");
}
