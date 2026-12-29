//! The store, judged by `e2fsck` (e2fsprogs): every disk the store writes
//! has to pass `e2fsck -fn`, and so does every disk a crash could leave
//! behind, once its journal is recovered, as Linux's dm-log-writes tests
//! do. And the store itself has to find every change it committed, and
//! none it did not finish.
//!
//! Needs `mke2fs` and `e2fsck`: on Debian and Ubuntu they come with
//! e2fsprogs, on macOS from Homebrew (`brew install e2fsprogs`). Without
//! them the tests are skipped, unless `SQUIRE_REQUIRE_JUDGES=1` (as in CI).

mod common;

use common::{DISK_MIB, Judges, bytes, judges, store_wasm, sum, write_sparse};
use squire_store::{Disk, Program, SECTOR_SIZE, Store, Zone};
use std::cell::Cell;
use std::sync::{Arc, Mutex, OnceLock};

/// What a crash test replays: every write and flush.
#[derive(Clone)]
enum Op {
    Write(u64, Vec<u8>),
    Flush,
}

/// A disk in memory that logs what is written to it.
struct MemDisk {
    data: Arc<Mutex<Vec<u8>>>,
    log: Arc<Mutex<Vec<Op>>>,
    /// How many more writes and flushes succeed, if not all.
    fail_after: Arc<Mutex<Option<usize>>>,
}

impl MemDisk {
    fn fail(&self) -> Result<(), String> {
        let mut left = self.fail_after.lock().unwrap();
        match *left {
            Some(0) => Err("the disk failed".into()),
            Some(n) => {
                *left = Some(n - 1);
                Ok(())
            }
            None => Ok(()),
        }
    }
}

impl Disk for MemDisk {
    fn sectors(&self) -> u64 {
        (self.data.lock().unwrap().len() / SECTOR_SIZE) as u64
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let at = sector as usize * SECTOR_SIZE;
        buf.copy_from_slice(&self.data.lock().unwrap()[at..at + buf.len()]);
        Ok(())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        self.fail()?;
        let at = sector as usize * SECTOR_SIZE;
        self.data.lock().unwrap()[at..at + data.len()].copy_from_slice(data);
        // One write per 4 KiB block, as a disk may tear a longer write
        // there.
        let mut log = self.log.lock().unwrap();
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
        self.log.lock().unwrap().push(Op::Flush);
        Ok(())
    }
}

thread_local! {
    /// The time that the stores of this thread's test see.
    static NOW: Cell<u64> = const { Cell::new(0) };
}

fn open(data: &Arc<Mutex<Vec<u8>>>, log: &Arc<Mutex<Vec<Op>>>) -> Store {
    open_failing(data, log, &Arc::default())
}

fn open_failing(
    data: &Arc<Mutex<Vec<u8>>>,
    log: &Arc<Mutex<Vec<Op>>>,
    fail_after: &Arc<Mutex<Option<usize>>>,
) -> Store {
    static PROGRAM: OnceLock<Program> = OnceLock::new();
    let program = PROGRAM.get_or_init(|| Program::new(&store_wasm()).unwrap());
    let disk = MemDisk {
        data: data.clone(),
        log: log.clone(),
        fail_after: fail_after.clone(),
    };
    let mut store = Store::on(program, Box::new(disk), Box::new(|| NOW.get())).unwrap();
    // It opens the disk now, not at the first change.
    store.entries(Zone::User, "").unwrap();
    store
}

/// Everything in the store: each file and folder by path and when it
/// changed, a file with its
/// contents (every version, checked against its hash) and labels; and the
/// compile cache's entries.
fn snapshot(store: &mut Store) -> Vec<String> {
    let mut out = Vec::new();
    for zone in [Zone::System, Zone::User, Zone::App("notes")] {
        walk(store, zone, "", &mut out);
    }
    for key in [KEY_A, KEY_B] {
        if let Some(data) = store.cache_get(key).unwrap() {
            out.push(format!("cache {key}: {} bytes, sum {}", data.len(), sum(&data)));
        }
    }
    out
}

fn walk(store: &mut Store, zone: Zone, folder: &str, out: &mut Vec<String>) {
    for entry in store.entries(zone, folder).unwrap() {
        let path = match folder {
            "" => entry.name,
            _ => format!("{folder}/{}", entry.name),
        };
        let Some(file) = entry.file else {
            out.push(format!("{zone:?} {path}/, changed {:?}", entry.modified));
            walk(store, zone, &path, out);
            continue;
        };
        let mut line = format!(
            "{zone:?} {path}: changed {:?}, {} bytes, version {}, labels {:?}",
            entry.modified,
            file.size,
            file.version,
            store.labels(zone, &path).unwrap()
        );
        for v in store.versions(zone, &path).unwrap() {
            let data = store.read(zone, &path, Some(v.number)).unwrap();
            line += &format!(", v{} at {} sum {}", v.number, v.time, sum(&data));
        }
        assert_eq!(store.read(zone, &path, None).unwrap().len() as u64, file.size);
        out.push(line);
    }
}

const KEY_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_B: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// A day, in seconds.
const DAY: u64 = 24 * 60 * 60;

/// Save as many versions of a file as there can be of one day, before
/// [`workload`] saves another.
fn save_drafts(store: &mut Store) {
    NOW.set(1_799_990_000);
    for i in 0..20 {
        let text = format!("draft {i}");
        store.write(Zone::User, "drafts.txt", text.as_bytes()).unwrap();
    }
}

/// What the tests do with a store: every kind of change, with small and
/// big files, a minute apart.
fn workload(store: &mut Store, mut after_each: impl FnMut(&mut Store)) {
    use Zone::User;
    let mut done = |store: &mut Store, result: Result<u32, String>| {
        result.unwrap();
        after_each(store);
        NOW.set(NOW.get() + 60);
    };
    macro_rules! step {
        ($call:ident($($arg:expr),*)) => {{
            let result = store.$call($($arg),*).map(|_| 0);
            done(store, result);
        }};
    }
    // Opening a file that is not there makes it: a change of its own.
    macro_rules! save {
        ($zone:expr, $path:expr, $data:expr) => {{
            step!(create_file($zone, $path));
            step!(write($zone, $path, $data));
        }};
    }
    NOW.set(1_800_000_000);
    step!(create_folder(User, "Documents"));
    save!(User, "Documents/note.txt", b"first draft");
    step!(write(
        User,
        "Documents/note.txt",
        b"second draft, longer than the first"
    ));
    // One saved in parts, and the same again.
    save!(User, "big.bin", &bytes((1 << 20) + 5000, 1));
    save!(User, "big-copy.bin", &bytes((1 << 20) + 5000, 1));
    step!(revert(User, "Documents/note.txt", 1));
    // The same contents again: the blob is there already.
    save!(User, "Documents/copy.txt", b"first draft");
    step!(rename(User, "Documents/copy.txt", "moved.txt", false));
    step!(copy(User, "big.bin", "Documents/big.bin"));
    step!(copy(User, "moved.txt", "Documents/note.txt"));
    step!(create_folder(User, "Photos"));
    for i in 0..8 {
        let photo = bytes(3000 + i * 1000, i as u8);
        save!(User, &format!("Photos/photo-{i:02}.jpg"), &photo);
    }
    for i in (0..8).step_by(3) {
        step!(remove(User, &format!("Photos/photo-{i:02}.jpg")));
    }
    step!(create_folder(User, "Empty"));
    step!(remove(User, "Empty"));
    // A folder with files in it moves into another, and a file replaces one.
    step!(create_folder(User, "Documents/Trips"));
    step!(rename(User, "Photos", "Documents/Trips/2027", false));
    step!(rename(
        User,
        "moved.txt",
        "Documents/Trips/2027/photo-01.jpg",
        true
    ));
    save!(Zone::App("notes"), "settings", b"theme=dark");
    step!(cache_put(KEY_A, &bytes(2 << 20, 7)));
    step!(cache_put(KEY_A, &bytes(3 << 20, 8)));
    step!(cache_put(KEY_B, b"small"));
    save!(Zone::System, "grants", b"none yet");
    step!(restore(User, "Photos/photo-03.jpg"));
    // The oldest version goes, and in a month what was deleted, which each
    // take some blobs with them.
    step!(write(User, "drafts.txt", b"one draft too many"));
    NOW.set(NOW.get() + 31 * DAY);
    save!(User, "later.txt", b"a month later");
    // One written to what these had, twice: the first goes a month later.
    save!(User, "again.bin", &bytes(700_000, 4));
    step!(remove(User, "again.bin"));
    NOW.set(NOW.get() + 31 * DAY);
    step!(create_folder(User, "Last"));
    save!(User, "Last/again.bin", &bytes(600_000, 5));
}

#[test]
fn what_the_store_writes_passes_e2fsck_and_reads_back() {
    let Some(judges) = judges("round-trip") else {
        return;
    };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let log = Arc::default();
    let mut store = open(&data, &log);
    assert_eq!(store.printed(), [format!("opened the disk ({DISK_MIB} MiB)")]);
    save_drafts(&mut store);
    let mut snapshots = Vec::new();
    workload(&mut store, |s| snapshots.push(snapshot(s)));
    let last = snapshots.last().unwrap().clone();
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after the workload");
    judges.check_blobs(&data.lock().unwrap(), "after the workload");
    // Everything is there after opening it again.
    let mut store = open(&data, &log);
    assert_eq!(snapshot(&mut store), last);
    let note = "Documents/note.txt";
    assert_eq!(store.read(Zone::User, note, None).unwrap(), b"first draft");
    let versions = store.versions(Zone::User, note).unwrap();
    assert_eq!(versions.len(), 4);
    assert_eq!(versions[2].hash, versions[0].hash);
    assert_eq!(numbers(&mut store, "drafts.txt"), Vec::from_iter(2..=21));
    assert_eq!(store.labels(Zone::User, note).unwrap(), ["private"]);
    assert_eq!(
        store.labels(Zone::App("notes"), "settings").unwrap(),
        ["app:notes"]
    );
    assert_eq!(store.cache_get(KEY_B).unwrap().unwrap(), b"small");
    assert_eq!(store.cache_get(&"f".repeat(64)).unwrap(), None);
}

#[test]
fn places_never_lead_out_of_their_zone() {
    use Zone::User;
    let Some(judges) = judges("places") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    for bad in ["..", "../system", "a/../../x", "/squire", "", "a//b", "./a"] {
        assert!(store.write(User, bad, b"x").is_err(), "{bad:?}");
        assert!(store.create_folder(User, bad).is_err(), "{bad:?}");
    }
    // An app's name goes into its files' labels, one per line.
    for bad in ["../user", "notes\nsystem", "a:b", "tab\there"] {
        assert!(store.entries(Zone::App(bad), "").is_err(), "{bad:?}");
    }
    // Errors leave the store as it was.
    store.create_folder(User, "folder").unwrap();
    store.write(User, "folder/x", b"x").unwrap();
    let before = snapshot(&mut store);
    let fails = |result: Result<(), String>, why: &str| {
        let e = result.unwrap_err();
        assert!(e.contains(why), "{e:?}, not {why:?}");
    };
    fails(
        store.write(User, "no/such/file", b"x").map(drop),
        "there is no such folder",
    );
    fails(store.create_folder(User, "a/b"), "there is no such folder");
    fails(store.create_folder(User, "folder/x/y"), "not a folder");
    fails(store.create_folder(User, "folder"), "already");
    fails(store.remove(User, "folder"), "not empty");
    fails(store.remove(User, "nothing"), "nothing");
    fails(store.read(User, "folder", None).map(drop), "folder is a folder");
    fails(store.read(User, "folder/x", Some(2)).map(drop), "no version 2");
    fails(store.revert(User, "folder/x", 0).map(drop), "no version 0");
    fails(store.entries(User, "folder/x").map(drop), "is a file");
    fails(store.rename(User, "nothing", "other", false), "nothing");
    fails(store.rename(User, "folder", "folder/x", false), "into itself");
    fails(store.rename(User, "folder", "folder/x/y", false), "not a folder");
    fails(store.rename(User, "folder/x", "folder", true), "already");
    // Compile cache entries come in order, and whole.
    fails(store.cache_put_part("abc", 0, b"x"), "64 lowercase hex digits");
    fails(store.cache_put_part(KEY_A, 1, b"x"), "not started");
    store.cache_put_part(KEY_A, 0, b"x").unwrap();
    fails(store.cache_put_part(KEY_A, 2, b"x"), "in order");
    fails(store.cache_put_done(KEY_A, 2), "not all there");
    assert_eq!(snapshot(&mut store), before);
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after errors");
}

/// Every disk a crash could leave: the writes up to each flush, and some
/// of the writes after it (a disk may write them in any order until the
/// next flush).
#[test]
fn every_crash_recovers_to_a_whole_change() {
    let Some(judges) = judges("crash") else { return };
    let base = judges.mkfs();
    // What is there before the log starts: the store's folders, and drafts.
    let data = Arc::new(Mutex::new(base));
    save_drafts(&mut open(&data, &Arc::default()));
    let base = data.lock().unwrap().clone();
    let log: Arc<Mutex<Vec<Op>>> = Arc::default();
    let mut store = open(&data, &log);
    // Where the log was after each change, and what the store held then.
    let mut ends = vec![(0, snapshot(&mut store))];
    workload(&mut store, |s| {
        let end = log.lock().unwrap().len();
        ends.push((end, snapshot(s)));
    });
    drop(store);
    let log = log.lock().unwrap().clone();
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
                debugfs: judges.debugfs.clone(),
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
                    let data = Arc::new(Mutex::new(image));
                    let mut store = open(&data, &Arc::default());
                    let state = snapshot(&mut store);
                    let finished = ends.iter().rposition(|(end, _)| *end <= epoch_start).unwrap();
                    assert!(
                        ends[finished..].iter().any(|(_, s)| *s == state),
                        "{what}: the store recovered to a state no change left:\n{state:#?}"
                    );
                    drop(store);
                    let what = format!("{what}, after the store recovered it");
                    judges.check(&data.lock().unwrap(), false, &what);
                    judges.check_blobs(&data.lock().unwrap(), &what);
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
    heals("failures", &bytes(100_000, 3));
}

/// The same for one saved in parts, of which nothing is left over.
#[test]
fn a_failed_write_of_parts_heals_once_the_disk_works() {
    heals("failures-in-parts", &bytes(600_000, 3));
}

fn heals(test: &str, after: &[u8]) {
    let Some(judges) = judges(test) else { return };
    let base = Arc::new(Mutex::new(judges.mkfs()));
    let note = "note.txt";
    open(&base, &Arc::default())
        .write(Zone::User, note, b"before")
        .unwrap();
    // How many failures left a commit for the store to finish.
    let mut finished = 0;
    for n in 0.. {
        let data = Arc::new(Mutex::new(base.lock().unwrap().clone()));
        let fail_after = Arc::new(Mutex::new(None));
        let mut store = open_failing(&data, &Arc::default(), &fail_after);
        *fail_after.lock().unwrap() = Some(n);
        let first = store.write(Zone::User, note, after);
        if first.is_ok() {
            assert!(n > 3, "the change needs more than {n} writes");
            assert!(finished > 0, "no failure left a commit to finish");
            eprintln!("{n} failures, {finished} finished");
            break;
        }
        *fail_after.lock().unwrap() = None;
        // The store heals itself (replaying the journal) once the disk
        // works again.
        store.write(Zone::User, note, b"more").unwrap();
        let versions = store.versions(Zone::User, note).unwrap().len();
        assert!(versions == 2 || versions == 3, "{versions} versions");
        finished += usize::from(versions == 3);
        assert_eq!(store.read(Zone::User, note, None).unwrap(), b"more");
        judges.check(
            &data.lock().unwrap(),
            false,
            &format!("healed after failing after {n} writes"),
        );
        drop(store);
        let mut store = open(&data, &Arc::default());
        assert_eq!(store.read(Zone::User, note, None).unwrap(), b"more");
        store.write(Zone::User, note, b"again").unwrap();
        drop(store);
        judges.check(&data.lock().unwrap(), false, &format!("failing after {n} writes"));
    }
}

/// The compile cache stays under a quarter of the disk, keeping the entry
/// just put.
#[test]
fn the_compile_cache_stays_small() {
    let Some(judges) = judges("cache-limit") else {
        return;
    };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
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
    judges.check(&data.lock().unwrap(), false, "after pruning the cache");
}

/// What is saved can be read back: a file larger than one call can pass, or
/// than the journal takes at once, and one with a longer list of versions
/// than one read gives.
#[test]
fn large_files_and_long_lists_read_back() {
    let Some(judges) = judges("large") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    let large = bytes((20 << 20) + 1, 7);
    store.write(Zone::User, "large", &large).unwrap();
    assert!(store.read(Zone::User, "large", None).unwrap() == large);
    let e = store
        .write_all(Zone::User, "large", &large[..(1 << 20) + 1])
        .unwrap_err();
    assert!(e.contains("as a stream"), "{e}");
    let e = store.read_all(Zone::User, "large").unwrap_err();
    assert!(e.contains("as a stream"), "{e}");
    assert_eq!(store.versions(Zone::User, "large").unwrap().len(), 1);
    // The most that one call takes, and sizes around a part's.
    for size in [1 << 20, (256 << 10) - 1, 256 << 10, (256 << 10) + 1] {
        store.write_all(Zone::User, "all", &large[..size]).unwrap();
        assert!(store.read(Zone::User, "all", None).unwrap() == large[..size]);
        let hash = store.versions(Zone::User, "all").unwrap().pop().unwrap().hash;
        store.write(Zone::User, "parts", &large[1..=size]).unwrap();
        assert!(store.read_all(Zone::User, "parts").unwrap() == large[1..=size]);
        store.write(Zone::User, "parts", &large[..size]).unwrap();
        assert_eq!(
            store.versions(Zone::User, "parts").unwrap().pop().unwrap().hash,
            hash
        );
    }
    store.remove(Zone::User, "all").unwrap();
    store.remove(Zone::User, "parts").unwrap();
    store.write(Zone::User, "often", b"saved").unwrap();
    let hash = store.versions(Zone::User, "often").unwrap()[0].hash.clone();
    drop(store);

    // As if it had been saved 20,000 times in one day.
    let list = judges.dir.join("list");
    let lines: String = (1..=20_000).map(|n| format!("{n} {hash} 5 0\n")).collect();
    assert!(lines.len() > 1 << 20);
    std::fs::write(&list, format!("squire-file 2\n{lines}")).unwrap();
    let disk = judges.dir.join("disk.img");
    std::fs::write(&disk, &*data.lock().unwrap()).unwrap();
    judges.debugfs(
        &disk,
        &format!("write {} /squire/zones/user/listed", list.display()),
    );
    let blob = format!("/squire/blobs/{}/{hash}", &hash[..2]);
    judges.debugfs(&disk, &format!("ea_set {blob} user.squire.uses 20001"));
    *data.lock().unwrap() = std::fs::read(&disk).unwrap();
    let mut store = open(&data, &Arc::default());
    assert_eq!(store.write(Zone::User, "listed", b"more").unwrap(), 20_001);
    assert_eq!(store.read(Zone::User, "listed", None).unwrap(), b"more");
    assert_eq!(store.read(Zone::User, "listed", Some(20_000)).unwrap(), b"saved");
    // One change drops only so many.
    assert_eq!(store.versions(Zone::User, "listed").unwrap().len(), 19_501);
    let listed = store.entries(Zone::User, "").unwrap();
    assert_eq!(listed.len(), 3);
    // Nor does erasing the file do it in one.
    NOW.set(1_800_000_000);
    store.remove(Zone::User, "listed").unwrap();
    NOW.set(NOW.get() + 31 * DAY);
    let started = std::time::Instant::now();
    store.write(Zone::User, "large", b"small").unwrap();
    eprintln!("erased a file with 19,501 versions in {:?}", started.elapsed());
    let trash = judges.dir.join("trash.img");
    std::fs::write(&trash, &*data.lock().unwrap()).unwrap();
    assert_eq!(judges.names_in(&trash, "/squire/trash"), [""; 0]);
    drop(store);
    judges.check(&data.lock().unwrap(), false, "large files");
    judges.check_blobs(&data.lock().unwrap(), "large files");
}

/// Folders move with all that is in them, and what moves replaces what was
/// there, unless that would lose what is in a folder.
#[test]
fn folders_move_and_files_are_replaced() {
    use Zone::User;
    let Some(judges) = judges("moves") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    for folder in ["a", "a/b", "a/b/c", "d", "empty"] {
        store.create_folder(User, folder).unwrap();
    }
    store.write(User, "a/b/c/deep", b"one").unwrap();
    store.write(User, "a/b/c/deep", b"two").unwrap();
    store.rename(User, "a/b", "d/e", false).unwrap();
    assert_eq!(store.read(User, "d/e/c/deep", Some(1)).unwrap(), b"one");
    assert!(store.entries(User, "a").unwrap().is_empty());
    // Not to where nobody could open what is in it: 3,000 bytes are the most.
    let long = ["x"; 14].map(|x| x.repeat(200));
    for i in 0..long.len() {
        store.create_folder(User, &long[..=i].join("/")).unwrap();
    }
    let to = |name: usize| format!("{}/{}", long.join("/"), "y".repeat(name));
    let before = data.lock().unwrap().clone();
    let e = store.rename(User, "d/e", &to(165), false).unwrap_err();
    assert!(e.contains("'e' cannot move there"), "{e}");
    assert!(*data.lock().unwrap() == before, "something changed");
    let fits = 3000 - format!("/squire/zones/user/{}//c/deep", long.join("/")).len();
    assert!(store.rename(User, "d/e", &to(fits + 1), false).is_err());
    store.rename(User, "d/e", &to(fits), false).unwrap();
    let deep = format!("{}/c/deep", to(fits));
    assert_eq!(store.read(User, &deep, None).unwrap(), b"two");
    store.rename(User, &to(fits), "d/e", false).unwrap();

    // It can go on to a folder that was above it, but not into itself.
    store.rename(User, "d/e/c", "a/c", false).unwrap();
    store.rename(User, "a", "d/e/a", false).unwrap();
    let e = store.rename(User, "d", "d/e/a/c/d", false).unwrap_err();
    assert!(e.contains("into itself"), "{e}");

    // What is there stays, unless it is to be replaced.
    store.write(User, "new", b"new").unwrap();
    for (from, to) in [("new", "d/e/a/c/deep"), ("d/e/a", "empty")] {
        let e = store.rename(User, from, to, false).unwrap_err();
        assert!(e.contains("already"), "{e}");
    }
    assert_eq!(store.read(User, "d/e/a/c/deep", None).unwrap(), b"two");
    store.rename(User, "new", "d/e/a/c/deep", true).unwrap();
    assert_eq!(store.read(User, "d/e/a/c/deep", None).unwrap(), b"new");
    assert_eq!(store.versions(User, "d/e/a/c/deep").unwrap().len(), 1);
    store.rename(User, "d/e/a", "empty", true).unwrap();
    assert_eq!(store.read(User, "empty/c/deep", None).unwrap(), b"new");
    // Onto itself, nothing changes.
    store.rename(User, "empty", "empty", false).unwrap();
    store.rename(User, "empty/c/deep", "empty/c/deep", true).unwrap();
    assert_eq!(store.read(User, "empty/c/deep", None).unwrap(), b"new");
    store.write(User, "file", b"x").unwrap();
    for (from, to) in [("d", "empty"), ("file", "d"), ("d", "file")] {
        assert!(store.rename(User, from, to, true).is_err(), "{from} to {to}");
    }
    let before = snapshot(&mut store);
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after moving folders");
    // The files that were replaced are in the trash.
    judges.check_blobs(&data.lock().unwrap(), "after moving folders");
    assert_eq!(snapshot(&mut open(&data, &Arc::default())), before);
}

/// Files and folders have the time they changed, by the clock.
#[test]
fn files_have_dates() {
    use Zone::User;
    let Some(judges) = judges("dates") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    let dates = |store: &mut Store| {
        let all = store.entries(User, "").unwrap();
        all.into_iter().map(|e| (e.name, e.modified)).collect::<Vec<_>>()
    };
    let is = |name: &str, date: Option<u64>| (name.to_string(), date);
    // The clock does not know the time yet.
    store.write(User, "a", b"early").unwrap();
    assert_eq!(dates(&mut store), [is("a", None)]);
    // Past what 32 bits hold.
    NOW.set(5_000_000_000);
    store.create_folder(User, "folder").unwrap();
    store.write(User, "b", b"one").unwrap();
    NOW.set(5_000_000_100);
    store.write(User, "a", b"later").unwrap();
    store.write(User, "folder/c", b"new").unwrap();
    NOW.set(5_000_000_200);
    // Reading and moving a file do not change it.
    store.read(User, "a", None).unwrap();
    store.rename(User, "b", "d", false).unwrap();
    // Writing over what an unversioned file has gives it a date once a minute.
    store.create_unversioned(User, "e").unwrap();
    store.resize(User, "e", 9000).unwrap();
    store.write_at(User, "e", 0, &[1; 9000]).unwrap();
    for (now, date) in [(259, 200), (260, 260), (261, 260), (400, 400)] {
        NOW.set(5_000_000_000 + now);
        store.write_at(User, "e", 10, b"new").unwrap();
        assert!(
            dates(&mut store).contains(&is("e", Some(5_000_000_000 + date))),
            "at {now}"
        );
    }
    let expected = [
        is("a", Some(5_000_000_100)),
        is("d", Some(5_000_000_000)),
        is("e", Some(5_000_000_400)),
        is("folder", Some(5_000_000_100)),
    ];
    assert_eq!(dates(&mut store), expected);
    drop(store);
    assert_eq!(dates(&mut open(&data, &Arc::default())), expected);
    judges.check(&data.lock().unwrap(), false, "dates");
}

/// A disk that cannot be written can still be read, if no crash left
/// anything to finish.
#[test]
fn a_read_only_disk_can_be_read() {
    let Some(judges) = judges("read-only") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    open(&data, &Arc::default())
        .write(Zone::User, "note", b"text")
        .unwrap();
    let before = data.lock().unwrap().clone();
    let mut store = open_failing(&data, &Arc::default(), &Arc::new(Mutex::new(Some(0))));
    assert!(store.write(Zone::User, "note", b"new").is_err());
    assert_eq!(store.read(Zone::User, "note", None).unwrap(), b"text");
    assert!(*data.lock().unwrap() == before);
}

/// A stream that ends with an error leaves no version, and nothing on the
/// disk: more of them than would fit still leave room.
#[test]
fn a_stream_that_fails_leaves_nothing() {
    let Some(judges) = judges("failed-stream") else {
        return;
    };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    store.write(Zone::User, "note", b"text").unwrap();
    for size in [0, 10, 20 << 20, 20 << 20, 20 << 20] {
        let end = Err("the sender left".to_string());
        let e = store
            .write_stream(Zone::User, "note", &bytes(size, 1), end)
            .unwrap_err();
        assert_eq!(e, "the sender left");
        let end = Err("the sender left".to_string());
        let e = store
            .write_stream(Zone::User, "new", &bytes(size, 1), end)
            .unwrap_err();
        assert_eq!(e, "the sender left");
        assert_eq!(store.entries(Zone::User, "").unwrap().len(), 1);
    }
    // Nor does one to a file that is removed meanwhile, which stays so.
    for size in [10, 1 << 20] {
        let e = store
            .write_while_removed(Zone::User, "gone", &bytes(size, 1))
            .unwrap_err();
        assert!(e.contains("removed or moved"), "{e}");
        assert_eq!(store.entries(Zone::User, "").unwrap().len(), 1);
    }
    // One that does not fit fails too, and leaves room for one that does.
    let e = store.write(Zone::User, "note", &bytes(60 << 20, 1)).unwrap_err();
    assert!(e.contains("full"), "{e}");
    assert_eq!(store.versions(Zone::User, "note").unwrap().len(), 1);
    store.write(Zone::User, "other", &bytes(20 << 20, 2)).unwrap();
    assert_eq!(store.read(Zone::User, "note", None).unwrap(), b"text");
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after streams that failed");
    judges.check_blobs(&data.lock().unwrap(), "after streams that failed");

    // Nor does one that a crash cuts short, once the disk is opened again.
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let fail_after = Arc::new(Mutex::new(None));
    let mut store = open_failing(&data, &Arc::default(), &fail_after);
    *fail_after.lock().unwrap() = Some(300);
    let e = store.write(Zone::User, "cut", &bytes(30 << 20, 1)).unwrap_err();
    assert!(e.contains("the disk failed"), "{e}");
    drop(store);
    let mut store = open(&data, &Arc::default());
    assert!(store.entries(Zone::User, "").unwrap().is_empty());
    store.write(Zone::User, "cut", &bytes(30 << 20, 1)).unwrap();
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after a crash in a stream");
    judges.check_blobs(&data.lock().unwrap(), "after a crash in a stream");
}

/// A stream of contents that do not match their hash ends with an error,
/// wherever the damage is.
#[test]
fn damaged_contents_are_noticed() {
    let Some(judges) = judges("damaged") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let whole = bytes(1 << 20, 9);
    open(&data, &Arc::default())
        .write(Zone::User, "large", &whole)
        .unwrap();
    let block = whole[..4096].to_vec();
    let at = {
        let disk = data.lock().unwrap();
        // The only copy: the contents of a large file do not go to the journal.
        let copies: Vec<usize> = (0..disk.len())
            .step_by(4096)
            .filter(|&at| disk[at..at + 4096] == block)
            .collect();
        assert_eq!(copies.len(), 1);
        copies[0]
    };
    data.lock().unwrap()[at] ^= 1;
    let mut store = open(&data, &Arc::default());
    for result in [
        store.read(Zone::User, "large", None),
        store.read_all(Zone::User, "large"),
    ] {
        let e = result.unwrap_err();
        assert!(e.contains("does not match its hash"), "{e}");
    }
}

fn numbers(store: &mut Store, path: &str) -> Vec<u32> {
    let versions = store.versions(Zone::User, path).unwrap();
    versions.iter().map(|v| v.number).collect()
}

/// The newest 20 versions stay, and the last one of each day before.
#[test]
fn old_versions_go() {
    use Zone::User;
    let Some(judges) = judges("versions") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    // Midnight UTC.
    let day = 20_000 * DAY;
    let save = |store: &mut Store, i: u32| {
        assert_eq!(
            store.write(User, "note", format!("text {i}").as_bytes()).unwrap(),
            i
        );
    };
    for i in 1..=25 {
        NOW.set(day + u64::from(i));
        save(&mut store, i);
    }
    assert_eq!(numbers(&mut store, "note"), Vec::from_iter(6..=25));
    let e = store.read(User, "note", Some(5)).unwrap_err();
    assert!(e.contains("version 5 of the file was not kept"), "{e}");
    let e = store.revert(User, "note", 5).unwrap_err();
    assert!(e.contains("was not kept"), "{e}");
    judges.check_blobs(&data.lock().unwrap(), "after 25 versions");

    // The oldest is made the newest: its contents stay, though it goes.
    assert_eq!(store.revert(User, "note", 6).unwrap(), 26);
    assert_eq!(numbers(&mut store, "note"), Vec::from_iter(7..=26));
    assert_eq!(store.read(User, "note", None).unwrap(), b"text 6");
    assert_eq!(store.versions(User, "note").unwrap()[19].time, NOW.get());

    // The last version of that day outlives those of the next ones.
    for i in 27..=50 {
        NOW.set(day + DAY + u64::from(i));
        save(&mut store, i);
    }
    for i in 51..=75 {
        NOW.set(day + 2 * DAY + u64::from(i));
        save(&mut store, i);
    }
    let mut expected = vec![26, 50];
    expected.extend(56..=75);
    assert_eq!(numbers(&mut store, "note"), expected);
    assert_eq!(store.read(User, "note", Some(26)).unwrap(), b"text 6");
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after 75 versions");
    judges.check_blobs(&data.lock().unwrap(), "after 75 versions");
}

/// A reader of a version that a save drops meanwhile gets all of it. Its
/// room is free again once the reader is done or left, and after a crash.
#[test]
fn a_version_that_goes_is_read_to_its_end() {
    use Zone::User;
    let Some(judges) = judges("read-while-dropped") else {
        return;
    };
    let old = bytes((2 << 20) + 5000, 3);
    let base = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&base, &Arc::default());
    NOW.set(1_800_000_000);
    store.write(User, "note", &old).unwrap();
    for i in 2..=20 {
        store.write(User, "note", format!("text {i}").as_bytes()).unwrap();
    }
    drop(store);
    let base = base.lock().unwrap().clone();
    let free = |image: &[u8]| {
        // The superblock's count of free blocks.
        u32::from_le_bytes(image[1024 + 0xc..1024 + 0x10].try_into().unwrap())
    };
    for leaves in [false, true] {
        let data = Arc::new(Mutex::new(base.clone()));
        let log = Arc::default();
        let mut store = open(&data, &log);
        let read = store
            .read_while_saved(User, "note", 1, b"text 21", leaves)
            .unwrap();
        if leaves {
            assert!(
                read.len() < old.len() && old.starts_with(&read),
                "{} bytes",
                read.len()
            );
        } else {
            assert!(read == old, "{} bytes", read.len());
        }
        assert_eq!(numbers(&mut store, "note"), Vec::from_iter(2..=21));
        assert_eq!(store.read(User, "note", None).unwrap(), b"text 21");
        let what = format!("after it was read (left: {leaves})");
        judges.check(&data.lock().unwrap(), false, &what);
        judges.check_blobs(&data.lock().unwrap(), &what);
        let after = free(&data.lock().unwrap());
        assert!(after >= free(&base) + 500, "{what}: 2 MiB are free again");
        // The same contents can come back.
        store.write(User, "note", &old).unwrap();
        assert!(store.read(User, "note", None).unwrap() == old);
        drop(store);

        // A crash at each flush, also while it was read.
        let mut image = base.clone();
        let mut aside = 0;
        for (i, op) in log.lock().unwrap().iter().enumerate() {
            let Op::Write(sector, bytes) = op else {
                let what = format!("a crash at flush {i} (left: {leaves})");
                let disk = judges.dir.join("crashed.img");
                write_sparse(&disk, &image);
                aside += judges.names_in(&disk, "/squire/tmp").len();
                judges.check(&image, true, &what);
                let crashed = Arc::new(Mutex::new(image.clone()));
                let mut store = open(&crashed, &Arc::default());
                numbers(&mut store, "note");
                let image = crashed.lock().unwrap();
                judges.check(&image, false, &what);
                judges.check_blobs(&image, &what);
                continue;
            };
            let at = *sector as usize * SECTOR_SIZE;
            image[at..at + bytes.len()].copy_from_slice(bytes);
        }
        assert!(aside > 0, "no crash came while it was set aside");
    }
}

/// What only a deleted file has stays on the disk for 30 days.
#[test]
fn deleted_files_go_after_a_month() {
    use Zone::User;
    let Some(judges) = judges("deleted") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    let free = || {
        // The superblock's count of free blocks.
        let at = 1024 + 0xc;
        u32::from_le_bytes(data.lock().unwrap()[at..at + 4].try_into().unwrap())
    };
    let start = 1_800_000_000;
    NOW.set(start);
    let large = bytes(1 << 20, 9);
    store.write(User, "shared", b"in two files").unwrap();
    store.write(User, "large", b"in two files").unwrap();
    store.write(User, "large", &large).unwrap();
    // One deleted while the clock did not know the time.
    NOW.set(0);
    store.write(User, "timeless", b"deleted at no time").unwrap();
    store.remove(User, "timeless").unwrap();
    NOW.set(start);
    store.remove(User, "large").unwrap();
    store.create_unversioned(User, "app.db").unwrap();
    store.resize(User, "app.db", 1 << 20).unwrap();
    store.write_at(User, "app.db", 0, &large).unwrap();
    store.remove(User, "app.db").unwrap();
    // The name is free again.
    assert_eq!(store.write(User, "large", b"new").unwrap(), 1);
    judges.check_blobs(&data.lock().unwrap(), "after deleting");
    let before = free();

    NOW.set(start + 30 * DAY);
    store.write(User, "other", b"x").unwrap();
    assert!(before - free() < 10, "nothing went yet");
    judges.check_blobs(&data.lock().unwrap(), "after 30 days");

    // The next clean-up is an hour after the last one.
    NOW.set(start + 30 * DAY + 60 * 60);
    store.write(User, "other", b"y").unwrap();
    assert!(free() >= before + 512 - 10, "2 MiB are free again");
    assert_eq!(store.read(User, "shared", None).unwrap(), b"in two files");
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after a month");
    judges.check_blobs(&data.lock().unwrap(), "after a month");
}

/// Files that share their contents, as copies or because the same was saved
/// twice, each keep them when the others let go.
#[test]
fn shared_contents_stay_for_the_last_file() {
    use Zone::User;
    let Some(judges) = judges("shared") else { return };
    // Saved in one change, and in parts.
    for size in [100, 3 << 20] {
        let data = Arc::new(Mutex::new(judges.mkfs()));
        let mut store = open(&data, &Arc::default());
        let check = |what: &str| judges.check_blobs(&data.lock().unwrap(), &format!("{size} bytes, {what}"));
        let whole = bytes(size, 5);
        NOW.set(1_800_000_000);
        store.write(User, "first", &whole).unwrap();
        let hash = store.versions(User, "first").unwrap()[0].hash.clone();
        store.write(User, "again", &whole).unwrap();
        store.copy(User, "first", "copy").unwrap();
        // A second version of a file, and one of itself.
        store.write(User, "other", b"small").unwrap();
        store.copy(User, "first", "other").unwrap();
        store.copy(User, "first", "first").unwrap();
        check("copied");

        // The original's versions with them go as newer ones come.
        for i in 0..20 {
            store
                .write(User, "first", format!("text {i}").as_bytes())
                .unwrap();
        }
        assert_eq!(numbers(&mut store, "first"), Vec::from_iter(3..=22));
        check("dropped by the original");
        assert_eq!(store.read(User, "copy", None).unwrap(), whole);

        // Then two of the files go for good.
        store.remove(User, "again").unwrap();
        store.remove(User, "copy").unwrap();
        NOW.set(NOW.get() + 31 * DAY);
        store.write(User, "later", b"x").unwrap();
        check("deleted twice");
        assert_eq!(store.read(User, "other", None).unwrap(), whole);

        // With the last one the contents go too.
        store.remove(User, "other").unwrap();
        NOW.set(NOW.get() + 31 * DAY);
        store.write(User, "later", b"y").unwrap();
        check("deleted");
        drop(store);
        let data = data.lock().unwrap();
        judges.check(&data, false, "after sharing contents");
        let disk = judges.dir.join("shared.img");
        write_sparse(&disk, &data);
        let blobs = judges.names_in(&disk, &format!("/squire/blobs/{}", &hash[..2]));
        assert!(!blobs.contains(&hash), "the contents are still there");
    }
}

/// Deleted files come back as they were, to where they were.
#[test]
fn deleted_files_come_back() {
    use Zone::User;
    let Some(judges) = judges("restore") else { return };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    let deleted = |store: &mut Store, zone| {
        let all = store.deleted(zone).unwrap();
        all.into_iter().map(|d| (d.path, d.time)).collect::<Vec<_>>()
    };
    let is = |path: &str, time: u64| (path.to_string(), Some(time));
    let start = 1_800_000_000;
    let note = "a/b/note";
    NOW.set(start);
    store.create_folder(User, "a").unwrap();
    store.create_folder(User, "a/b").unwrap();
    store.write(User, note, b"one").unwrap();
    store.write(User, note, b"two").unwrap();
    store.remove(User, note).unwrap();
    NOW.set(start + 10);
    store.write(User, note, b"another").unwrap();
    // A file that is replaced is deleted too.
    store.write(User, "new", b"new").unwrap();
    store.rename(User, "new", note, true).unwrap();
    assert_eq!(deleted(&mut store, User), [is(note, start + 10), is(note, start)]);
    // An app sees only what was deleted from its own folder.
    store.write(Zone::App("notes"), "a", b"x").unwrap();
    store.remove(Zone::App("notes"), "a").unwrap();
    assert_eq!(deleted(&mut store, Zone::App("notes")), [is("a", start + 10)]);
    assert_eq!(deleted(&mut store, Zone::App("note")), []);

    let e = store.restore(User, note).unwrap_err();
    assert!(e.contains("already"), "{e}");
    let e = store.restore(User, "a/b/other").unwrap_err();
    assert!(e.contains("no file was deleted there"), "{e}");
    // The folders it was in come back too.
    store.rename(User, note, "third", false).unwrap();
    store.remove(User, "a/b").unwrap();
    store.remove(User, "a").unwrap();
    store.restore(User, note).unwrap();
    assert_eq!(store.read(User, note, None).unwrap(), b"another");
    // With that one out of the way, the one deleted before it.
    store.rename(User, note, "second", false).unwrap();
    store.restore(User, note).unwrap();
    assert_eq!(store.read(User, note, None).unwrap(), b"two");
    assert_eq!(store.read(User, note, Some(1)).unwrap(), b"one");
    assert_eq!(store.labels(User, note).unwrap(), ["private"]);
    assert_eq!(store.write(User, note, b"three").unwrap(), 3);
    assert_eq!(deleted(&mut store, User), []);
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after restoring");
    judges.check_blobs(&data.lock().unwrap(), "after restoring");
}

/// The unversioned files, with what they hold.
const UNVERSIONED: [&str; 2] = ["app.db", "app.db-journal"];

fn contents(store: &mut Store, path: &str) -> Vec<u8> {
    let size = store.unversioned_size(Zone::User, path).unwrap() as usize;
    let mut all = Vec::new();
    while all.len() < size {
        all.extend(
            store
                .read_at(Zone::User, path, all.len() as u64, 1 << 20)
                .unwrap(),
        );
    }
    all
}

#[test]
fn unversioned_files_change_in_place() {
    let Some(judges) = judges("unversioned") else {
        return;
    };
    let data = Arc::new(Mutex::new(judges.mkfs()));
    let mut store = open(&data, &Arc::default());
    let user = Zone::User;
    assert!(store.unversioned_size(user, "a.db").is_err(), "it is not there");
    store.create_unversioned(user, "a.db").unwrap();
    store.write(user, "note", b"hi").unwrap();

    // Neither is opened as the other.
    assert!(store.create_unversioned(user, "note").is_err());
    assert!(store.write(user, "a.db", b"hi").is_err());
    assert!(store.write_all(user, "a.db", b"hi").is_err());
    assert!(store.read(user, "a.db", Some(1)).is_err());
    assert!(store.copy(user, "note", "a.db").is_err());

    // It has no bytes past its end, and new ones are zeros.
    assert!(store.write_at(user, "a.db", 0, b"x").is_err());
    store.resize(user, "a.db", 10_000).unwrap();
    store.write_at(user, "a.db", 4090, b"0123456789").unwrap();
    assert!(store.write_at(user, "a.db", 9_999, b"xy").is_err());
    assert!(store.write_at(user, "a.db", u64::MAX, b"xy").is_err());
    store.resize(user, "a.db", 4095).unwrap();
    store.resize(user, "a.db", 9000).unwrap();
    let mut expected = vec![0; 9000];
    expected[4090..4095].copy_from_slice(b"01234");
    assert!(contents(&mut store, "a.db") == expected);
    assert_eq!(store.read_at(user, "a.db", 9000, 5).unwrap(), b"");

    // It can be read as a file, and a copy is unversioned too.
    assert!(store.read(user, "a.db", None).unwrap() == expected);
    assert!(store.read_all(user, "a.db").unwrap() == expected);
    assert!(store.copy(user, "a.db", "note").is_err());
    assert_eq!(store.copy(user, "a.db", "b.db"), Ok(0));
    assert!(contents(&mut store, "b.db") == expected);
    store.write_at(user, "b.db", 0, b"new").unwrap();
    assert!(contents(&mut store, "a.db") == expected);
    store.remove(user, "b.db").unwrap();

    // Also if that takes more than one part.
    store.create_unversioned(user, "big.db").unwrap();
    store.resize(user, "big.db", 700_000).unwrap();
    store.write_at(user, "big.db", 262_000, &[7; 300_000]).unwrap();
    store.create_unversioned(user, "big").unwrap();
    assert_eq!(store.copy(user, "big.db", "big"), Ok(0));
    assert!(contents(&mut store, "big") == contents(&mut store, "big.db"));
    store.remove(user, "big").unwrap();
    store.remove(user, "big.db").unwrap();

    // It moves as other files do.
    store.rename(user, "a.db", "c.db", false).unwrap();
    assert!(contents(&mut store, "c.db") == expected);
    let entries = store.entries(user, "").unwrap();
    let info = entries
        .iter()
        .map(|e| (e.name.as_str(), e.file.as_ref().unwrap()));
    let info: Vec<_> = info
        .map(|(name, i)| (name, i.size, i.version, i.unversioned))
        .collect();
    assert_eq!(info, [("c.db", 9000, 0, true), ("note", 2, 1, false)]);
    store.remove(user, "c.db").unwrap();
    drop(store);
    judges.check(&data.lock().unwrap(), false, "after changing unversioned files");
}

/// After a crash, all until the last flush is there, and of what was written
/// since any sector can be. What a file got more of is never what the disk
/// had there before.
#[test]
fn a_crash_loses_only_what_was_not_flushed() {
    let Some(judges) = judges("unversioned-crash") else {
        return;
    };
    let mut image = judges.mkfs();
    let mut rng = 0x9e37_79b9_7f4a_7c15u64;
    let mut below = move |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let mut held = [Vec::new(), Vec::new()];
    for round in 0..12u8 {
        let data = Arc::new(Mutex::new(image.clone()));
        let log: Arc<Mutex<Vec<Op>>> = Arc::default();
        let mut store = open(&data, &Arc::default());
        for path in UNVERSIONED {
            store.create_unversioned(Zone::User, path).unwrap();
        }
        drop(store);
        let base = data.lock().unwrap().clone();
        let mut store = open(&data, &log);
        // What the files held from each place in the log on, and whether
        // that was durable then.
        let mut states = vec![(0, true, held.clone())];
        for step in 0..40u8 {
            let which = below(2) as usize;
            if below(16) == 0 {
                // The other becomes a copy, in one step.
                store
                    .copy(Zone::User, UNVERSIONED[which], UNVERSIONED[1 - which])
                    .unwrap();
                held[1 - which] = held[which].clone();
                states.push((log.lock().unwrap().len(), true, held.clone()));
                continue;
            }
            let (path, now) = (UNVERSIONED[which], &mut held[which]);
            let durable = match below(16) {
                0 => {
                    // As at the end of a transaction.
                    let size = [0, below(300_000), now.len() as u64 / 2][below(3) as usize];
                    store.resize(Zone::User, path, size).unwrap();
                    now.resize(size as usize, 0);
                    true
                }
                1 => {
                    let size = now.len() as u64 + 1 + below(70_000);
                    store.resize(Zone::User, path, size).unwrap();
                    now.resize(size as usize, 0);
                    true
                }
                2..5 => {
                    store.flush(Zone::User, path).unwrap();
                    true
                }
                5 => {
                    let text = vec![step; below(20_000) as usize];
                    store.write(Zone::User, "other", &text).unwrap();
                    true
                }
                _ if now.is_empty() => continue,
                _ => {
                    let most = [600, 5_000, 40_000][below(3) as usize];
                    let at = below(now.len() as u64) as usize;
                    let count = (1 + below(most) as usize).min(now.len() - at);
                    let new = vec![1 + round.wrapping_mul(40).wrapping_add(step) % 250; count];
                    store.write_at(Zone::User, path, at as u64, &new).unwrap();
                    now[at..at + count].copy_from_slice(&new);
                    false
                }
            };
            for (path, now) in UNVERSIONED.iter().zip(&held) {
                assert!(
                    contents(&mut store, path) == *now,
                    "round {round}, step {step}: {path}"
                );
            }
            states.push((log.lock().unwrap().len(), durable, held.clone()));
        }
        drop(store);
        let log = log.lock().unwrap().clone();

        for _ in 0..12 {
            // A crash with `whole` writes, and some of those until the next
            // flush.
            let crash = match below(2) {
                0 => below(log.len() as u64 + 1) as usize,
                // As a change ends, which is rarely the end of a flush.
                _ => states[below(states.len() as u64) as usize].0,
            };
            let whole = log[..crash]
                .iter()
                .rposition(|op| matches!(op, Op::Flush))
                .map_or(0, |i| i + 1);
            let mut disk = base.clone();
            for (i, op) in log[..crash].iter().enumerate() {
                let Op::Write(sector, bytes) = op else { continue };
                if i < whole || below(2) == 0 {
                    let at = *sector as usize * SECTOR_SIZE;
                    disk[at..at + bytes.len()].copy_from_slice(bytes);
                }
            }
            let what = format!("round {round}, a crash after {crash} of {} writes", log.len());
            judges.check(&disk, true, &what);
            let data = Arc::new(Mutex::new(disk));
            let mut store = open(&data, &Arc::default());
            // What can be there: what was durable last, and all since then
            // that had begun.
            let first = states
                .iter()
                .rposition(|(end, durable, _)| *durable && *end <= crash)
                .unwrap();
            let last = states.iter().position(|(end, ..)| *end >= crash).unwrap();
            for (which, path) in UNVERSIONED.iter().enumerate() {
                let found = contents(&mut store, path);
                let can: Vec<&Vec<u8>> = states[first..=last.max(first)]
                    .iter()
                    .map(|s| &s.2[which])
                    .collect();
                assert!(
                    can.iter().any(|c| c.len() == found.len()),
                    "{what}: {path} has {} bytes",
                    found.len()
                );
                for (i, part) in found.chunks(SECTOR_SIZE).enumerate() {
                    let at = i * SECTOR_SIZE;
                    assert!(
                        can.iter().any(|c| c.get(at..at + part.len()) == Some(part)),
                        "{what}: {path} has something else from byte {at} on"
                    );
                }
            }
            drop(store);
            judges.check(&data.lock().unwrap(), false, &format!("{what}, once recovered"));
        }
        image = Arc::try_unwrap(data).unwrap().into_inner().unwrap();
    }
}
