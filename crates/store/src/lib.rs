//! The store (`system/store`, written in Squire) on the host: `squire-mkimage`
//! makes disk images with it, and the tests here judge what it writes.
//!
//! The store runs in Wasmtime as it does on the device, on any [`Disk`].

use futures::channel::oneshot;
use futures::executor::block_on;
use squire_engine::Tier;
use wasmtime::component::{Component, FutureReader, HasSelf, Linker, ResourceAny, StreamReader};
use wasmtime::{Engine, Error, Result};

mod streams;

mod bindings {
    wasmtime::component::bindgen!({
        inline: "
            package squire:store-host;
            world exports {
                import squire:console/console@0.1.0;
                import squire:block/block-device@0.1.0;
                import squire:clock/wall-clock@0.1.0;
                import squire:link/optional@0.1.0;
                export squire:storage/files@0.1.0;
                export squire:storage/zones@0.1.0;
                export squire:storage/compile-cache@0.1.0;
            }
        ",
        path: [
            "../../wit/clock.wit",
            "../../wit/console.wit",
            "../../wit/link.wit",
            "../../wit/gen/squire-block.wit",
            "../../wit/gen/squire-storage.wit",
        ],
        world: "squire:store-host/exports",
        // To call it while a save is under way.
        exports: { "squire:storage/files@0.1.0.[method]folder.remove": async | store },
    });
}

pub use bindings::exports::squire::storage::files::{Deleted, Entry, FileInfo, Version};
use bindings::squire::{block::block_device, clock::wall_clock, console::console, link::optional};

/// How `mke2fs` makes a Squire disk: ext4 with only the features the store
/// writes, checksums of its metadata (whole ones take `64bit`), 4 KiB blocks,
/// a journal of 16 MiB, and a fixed UUID so that images are reproducible.
/// Arguments before the image's path (and `-d DIR`, to fill it).
pub const MKE2FS_ARGS: [&str; 14] = [
    "-q",
    "-F",
    "-t",
    "ext4",
    "-b",
    "4096",
    "-I",
    "256",
    "-O",
    "none,has_journal,ext_attr,resize_inode,dir_index,filetype,extent,flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize,64bit,metadata_csum",
    "-J",
    "size=16",
    "-U",
    "5e1f0c2a-7d1b-4c6e-9a3f-5157c0de0001",
];

/// The most bytes of a compile cache entry one call writes or reads
/// (`system/storage.sq`).
pub const CACHE_PART: usize = 256 * 1024;

/// The size of a disk sector, which [`Disk`]s are read and written in.
pub const SECTOR_SIZE: usize = 512;

/// A disk: what the block driver serves on the device.
pub trait Disk: Send {
    /// The disk's size, in [`SECTOR_SIZE`] sectors.
    fn sectors(&self) -> u64;
    /// Read `buf.len()` bytes (whole sectors) from sector `sector`.
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String>;
    /// Write `data` (whole sectors) at sector `sector`. It may sit in the
    /// disk's cache until [`Disk::flush`].
    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String>;
    /// Make every write so far durable.
    fn flush(&mut self) -> Result<(), String>;
}

/// Tells the time, in seconds since 1970.
pub type Clock = Box<dyn Fn() -> u64 + Send>;

struct Host {
    disk: Box<dyn Disk>,
    clock: Clock,
    /// What the store printed.
    printed: Vec<String>,
}

impl console::Host for Host {
    fn print(&mut self, line: String) {
        self.printed.push(line);
    }
}

impl wall_clock::Host for Host {
    fn now(&mut self) -> u64 {
        (self.clock)()
    }
}

/// The store can do without its disk on the device. Here it always has one.
impl optional::Host for Host {
    fn is_available(&mut self, _: String) -> bool {
        true
    }

    fn why_missing(&mut self, _: String) -> optional::Missing {
        unreachable!("nothing is missing")
    }
}

impl block_device::Host for Host {
    fn sectors(&mut self) -> Result<u64, String> {
        Ok(self.disk.sectors())
    }

    fn read_only(&mut self) -> Result<bool, String> {
        Ok(false)
    }

    fn read(&mut self, sector: u64, count: u32) -> Result<Vec<u8>, String> {
        self.check(sector, count as usize * SECTOR_SIZE)?;
        let mut data = vec![0; count as usize * SECTOR_SIZE];
        self.disk.read(sector, &mut data)?;
        Ok(data)
    }

    fn write(&mut self, sector: u64, data: Vec<u8>) -> Result<(), String> {
        self.check(sector, data.len())?;
        self.disk.write(sector, &data)
    }

    fn flush(&mut self) -> Result<(), String> {
        self.disk.flush()
    }
}

impl Host {
    /// Fail as the block driver does unless `len` bytes at `sector` are 1 to
    /// 128 sectors of the disk.
    fn check(&self, sector: u64, len: usize) -> Result<(), String> {
        let count = len / SECTOR_SIZE;
        if !len.is_multiple_of(SECTOR_SIZE) || !(1..=128).contains(&count) {
            return Err(format!("a request of {len} bytes, not of 1 to 128 sectors"));
        }
        if sector + count as u64 > self.disk.sectors() {
            return Err("a request past the end of the disk".into());
        }
        Ok(())
    }
}

/// The store, compiled to run on any number of disks.
#[derive(Clone)]
pub struct Program {
    engine: Engine,
    component: Component,
}

impl Program {
    /// The store whose WebAssembly is `wasm`.
    pub fn new(wasm: &[u8]) -> Result<Program> {
        let engine = Engine::new(&Tier::Optimized.config(None)?)?;
        let component = Component::new(&engine, wasm)?;
        Ok(Program { engine, component })
    }
}

/// A running store. Its errors are the store's own, or say that it trapped.
pub struct Store {
    store: wasmtime::Store<Host>,
    instance: bindings::Exports,
}

/// A zone (see `system/storage.sq`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone<'a> {
    System,
    User,
    App(&'a str),
}

impl Store {
    /// The store on `disk`, which gives what it changes the times that `clock`
    /// tells. It opens the disk when it is first used.
    pub fn on(program: &Program, disk: Box<dyn Disk>, clock: Clock) -> Result<Store> {
        let mut linker = Linker::new(&program.engine);
        bindings::Exports::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)?;
        let host = Host {
            disk,
            clock,
            printed: Vec::new(),
        };
        let mut store = wasmtime::Store::new(&program.engine, host);
        // Nothing moves the engine's epoch on.
        store.set_epoch_deadline(1);
        let instance = bindings::Exports::instantiate(&mut store, &program.component, &linker)?;
        Ok(Store { store, instance })
    }

    /// What it printed so far.
    pub fn printed(&self) -> &[String] {
        &self.store.data().printed
    }

    /// Run `f` with the folder of `zone`.
    fn in_zone<T>(
        &mut self,
        zone: Zone,
        f: impl FnOnce(&mut Store, ResourceAny) -> Result<T, String>,
    ) -> Result<T, String> {
        let zones = self.instance.squire_storage_zones();
        let folder = flat(match zone {
            Zone::System => zones.call_system(&mut self.store),
            Zone::User => zones.call_user(&mut self.store),
            Zone::App(name) => zones.call_app(&mut self.store, name),
        })?;
        let result = f(self, folder);
        self.drop(folder)?;
        result
    }

    /// Run `f` with the file `path` of `zone`.
    fn with_file<T>(
        &mut self,
        zone: Zone,
        path: &str,
        create: bool,
        f: impl FnOnce(&mut Store, ResourceAny) -> Result<T, String>,
    ) -> Result<T, String> {
        self.in_zone(zone, |s, folder| {
            let folders = s.instance.squire_storage_files().folder();
            let file = flat(folders.call_open_file(&mut s.store, folder, path, create))?;
            let result = f(s, file);
            s.drop(file)?;
            result
        })
    }

    fn drop(&mut self, handle: ResourceAny) -> Result<(), String> {
        handle.resource_drop(&mut self.store).map_err(trapped)
    }

    /// What is in the folder `path` of `zone`, or in the zone if it is "".
    pub fn entries(&mut self, zone: Zone, path: &str) -> Result<Vec<Entry>, String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            if path.is_empty() {
                return flat(folders.call_entries(&mut s.store, root));
            }
            let folder = flat(folders.call_open_folder(&mut s.store, root, path))?;
            let entries = flat(folders.call_entries(&mut s.store, folder));
            s.drop(folder)?;
            entries
        })
    }

    /// Make the folder `path`, whose parent has to exist.
    pub fn create_folder(&mut self, zone: Zone, path: &str) -> Result<(), String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            let folder = flat(folders.call_create_folder(&mut s.store, root, path))?;
            s.drop(folder)
        })
    }

    /// Remove the file or empty folder `path`.
    pub fn remove(&mut self, zone: Zone, path: &str) -> Result<(), String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            let call = s
                .store
                .run_concurrent(async |store| folders.call_remove(store, root, path.to_string()).await);
            flat(block_on(call).flatten())
        })
    }

    /// Save the newest version of the file `from` as the newest of `to`.
    /// Returns the version's number.
    pub fn copy(&mut self, zone: Zone, from: &str, to: &str) -> Result<u32, String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            let call = s
                .store
                .run_concurrent(async |store| folders.call_copy(store, root, from.into(), to.into()).await);
            flat(block_on(call).flatten())
        })
    }

    /// The files deleted from `zone`, the last one first.
    pub fn deleted(&mut self, zone: Zone) -> Result<Vec<Deleted>, String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            flat(folders.call_deleted(&mut s.store, root))
        })
    }

    /// Bring back the file that was deleted from `path` last.
    pub fn restore(&mut self, zone: Zone, path: &str) -> Result<(), String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            let file = flat(folders.call_restore(&mut s.store, root, path))?;
            s.drop(file)
        })
    }

    /// Move the file or folder `from` to `to`, in place of what is there if
    /// `replace`.
    pub fn rename(&mut self, zone: Zone, from: &str, to: &str, replace: bool) -> Result<(), String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            flat(folders.call_rename(&mut s.store, root, from, to, replace))
        })
    }

    /// Make the file `path`, with no versions, if it is not there.
    pub fn create_file(&mut self, zone: Zone, path: &str) -> Result<(), String> {
        self.with_file(zone, path, true, |_, _| Ok(()))
    }

    /// Save `data` as the newest version of the file `path`, which is made
    /// first if it is not there. Returns the version's number.
    pub fn write(&mut self, zone: Zone, path: &str, data: &[u8]) -> Result<u32, String> {
        self.write_stream(zone, path, data, Ok(()))
    }

    /// `write`, of a stream that ends as `end` says after `data`.
    pub fn write_stream(
        &mut self,
        zone: Zone,
        path: &str,
        data: &[u8],
        end: Result<(), String>,
    ) -> Result<u32, String> {
        self.in_zone(zone, |s, root| {
            let folders = s.instance.squire_storage_files().folder();
            let store = &mut s.store;
            let stream = StreamReader::new(&mut *store, data.to_vec()).map_err(trapped)?;
            let end = FutureReader::new(&mut *store, async { wasmtime::error::Ok(end) }).map_err(trapped)?;
            let path = path.to_string();
            let call =
                store.run_concurrent(async |store| folders.call_save(store, root, path, (stream, end)).await);
            flat(block_on(call).flatten())
        })
    }

    /// `write`, but the file is removed before all of `data` has come.
    pub fn write_while_removed(&mut self, zone: Zone, path: &str, data: &[u8]) -> Result<u32, String> {
        self.with_file(zone, path, true, |s, file| {
            s.in_zone(zone, |s, root| {
                let storage = s.instance.squire_storage_files();
                let (files, folders) = (storage.file(), storage.folder());
                let store = &mut s.store;
                let (removed, wait) = oneshot::channel();
                let stream = StreamReader::new(&mut *store, data.to_vec()).map_err(trapped)?;
                // The stream has not ended until this says so.
                let end = FutureReader::new(&mut *store, async { wait.await.map(Ok) }).map_err(trapped)?;
                let call = store.run_concurrent(async |store| {
                    let save = files.call_write(store, file, (stream, end));
                    let remove = async {
                        let result = folders.call_remove(store, root, path.to_string()).await;
                        _ = removed.send(());
                        result
                    };
                    let (saved, removed) = futures::join!(save, remove);
                    removed?.expect("the file is there to remove");
                    saved
                });
                flat(block_on(call).flatten())
            })
        })
    }

    /// Save `data` as `write` does, with one call.
    pub fn write_all(&mut self, zone: Zone, path: &str, data: &[u8]) -> Result<u32, String> {
        self.with_file(zone, path, true, |s, file| {
            let files = s.instance.squire_storage_files().file();
            flat(files.call_write_all(&mut s.store, file, data))
        })
    }

    /// The contents of the file `path`: version `version`, or the newest.
    pub fn read(&mut self, zone: Zone, path: &str, version: Option<u32>) -> Result<Vec<u8>, String> {
        let Some(version) = version else {
            return self.with_file(zone, path, false, |s, file| {
                let files = s.instance.squire_storage_files().file();
                let call = s
                    .store
                    .run_concurrent(async |store| match files.call_read(store, file).await? {
                        Ok(stream) => streams::read(store, stream).await,
                        Err(why) => Ok(Err(why)),
                    });
                flat(block_on(call).flatten())
            });
        };
        self.with_history(zone, path, |s, history| {
            let histories = s.instance.squire_storage_files().history();
            let call = s.store.run_concurrent(async |store| {
                match histories.call_read(store, history, version).await? {
                    Ok(stream) => streams::read(store, stream).await,
                    Err(why) => Ok(Err(why)),
                }
            });
            flat(block_on(call).flatten())
        })
    }

    /// `read` of version `version`, but `data` is saved as the newest one as
    /// soon as the first bytes have come. Then the rest comes too, or, if
    /// `leaves`, the reader goes with what it has.
    pub fn read_while_saved(
        &mut self,
        zone: Zone,
        path: &str,
        version: u32,
        data: &[u8],
        leaves: bool,
    ) -> Result<Vec<u8>, String> {
        self.with_file(zone, path, false, |s, file| {
            s.with_history(zone, path, |s, history| {
                let storage = s.instance.squire_storage_files();
                let (files, histories) = (storage.file(), storage.history());
                let store = &mut s.store;
                let new = StreamReader::new(&mut *store, data.to_vec()).map_err(trapped)?;
                let end =
                    FutureReader::new(&mut *store, async { wasmtime::error::Ok(Ok(())) }).map_err(trapped)?;
                let (stopped, begun) = oneshot::channel();
                let (go_on, wait) = oneshot::channel();
                let pause = streams::Pause {
                    stopped: Some(stopped),
                    go_on: wait,
                };
                let call = store.run_concurrent(async |store| {
                    let read = async {
                        match histories.call_read(store, history, version).await? {
                            Ok(stream) => streams::read_with(store, stream, Some(pause)).await,
                            Err(why) => Ok(Err(why)),
                        }
                    };
                    let save = async {
                        // It fails if the read ended before that.
                        begun.await?;
                        let result = files.call_write(store, file, (new, end)).await;
                        if leaves {
                            drop(go_on);
                        } else {
                            _ = go_on.send(());
                        }
                        result
                    };
                    let (read, saved) = futures::join!(read, save);
                    saved?.expect("it can be saved");
                    read
                });
                flat(block_on(call).flatten())
            })
        })
    }

    /// The contents of the file `path` as `read` gives them, with one call.
    pub fn read_all(&mut self, zone: Zone, path: &str) -> Result<Vec<u8>, String> {
        self.with_file(zone, path, false, |s, file| {
            let files = s.instance.squire_storage_files().file();
            flat(files.call_read_all(&mut s.store, file))
        })
    }

    /// The versions of the file `path`, oldest first.
    pub fn versions(&mut self, zone: Zone, path: &str) -> Result<Vec<Version>, String> {
        self.with_history(zone, path, |s, history| {
            let histories = s.instance.squire_storage_files().history();
            flat(histories.call_versions(&mut s.store, history))
        })
    }

    /// Make version `version` of the file `path` its newest again. Returns
    /// the new version's number.
    pub fn revert(&mut self, zone: Zone, path: &str, version: u32) -> Result<u32, String> {
        self.with_history(zone, path, |s, history| {
            let histories = s.instance.squire_storage_files().history();
            flat(histories.call_revert(&mut s.store, history, version))
        })
    }

    /// Run `f` with the versions of the file `path` of `zone`.
    fn with_history<T>(
        &mut self,
        zone: Zone,
        path: &str,
        f: impl FnOnce(&mut Store, ResourceAny) -> Result<T, String>,
    ) -> Result<T, String> {
        self.with_file(zone, path, false, |s, file| {
            let files = s.instance.squire_storage_files().file();
            let history = flat(files.call_history(&mut s.store, file))?;
            let history = history.ok_or("the file keeps no versions")?;
            let result = f(s, history);
            s.drop(history)?;
            result
        })
    }

    /// Run `f` with the unversioned file `path` of `zone`, which is made if
    /// it is not there and `create`.
    fn with_unversioned<T>(
        &mut self,
        zone: Zone,
        path: &str,
        create: bool,
        f: impl FnOnce(&mut Store, ResourceAny) -> Result<T, String>,
    ) -> Result<T, String> {
        self.in_zone(zone, |s, folder| {
            let folders = s.instance.squire_storage_files().folder();
            let data = flat(folders.call_open_unversioned(&mut s.store, folder, path, create))?;
            let result = f(s, data);
            s.drop(data)?;
            result
        })
    }

    /// Make the unversioned file `path`, if it is not there.
    pub fn create_unversioned(&mut self, zone: Zone, path: &str) -> Result<(), String> {
        self.with_unversioned(zone, path, true, |_, _| Ok(()))
    }

    /// The size of the unversioned file `path`.
    pub fn unversioned_size(&mut self, zone: Zone, path: &str) -> Result<u64, String> {
        self.with_unversioned(zone, path, false, |s, data| {
            let all = s.instance.squire_storage_files().unversioned_file();
            flat(all.call_size(&mut s.store, data))
        })
    }

    /// The `count` bytes from byte `offset` of the unversioned file `path`,
    /// or fewer where it ends.
    pub fn read_at(&mut self, zone: Zone, path: &str, offset: u64, count: u32) -> Result<Vec<u8>, String> {
        self.with_unversioned(zone, path, false, |s, data| {
            let all = s.instance.squire_storage_files().unversioned_file();
            flat(all.call_read(&mut s.store, data, offset, count))
        })
    }

    /// Write `new` in the unversioned file `path`, from byte `offset` on.
    pub fn write_at(&mut self, zone: Zone, path: &str, offset: u64, new: &[u8]) -> Result<(), String> {
        self.with_unversioned(zone, path, false, |s, data| {
            let all = s.instance.squire_storage_files().unversioned_file();
            flat(all.call_write(&mut s.store, data, offset, new))
        })
    }

    /// Make the unversioned file `path` `size` bytes long.
    pub fn resize(&mut self, zone: Zone, path: &str, size: u64) -> Result<(), String> {
        self.with_unversioned(zone, path, false, |s, data| {
            let all = s.instance.squire_storage_files().unversioned_file();
            flat(all.call_set_size(&mut s.store, data, size))
        })
    }

    /// Make what was written to the file `path` durable.
    pub fn flush(&mut self, zone: Zone, path: &str) -> Result<(), String> {
        self.with_unversioned(zone, path, false, |s, data| {
            let all = s.instance.squire_storage_files().unversioned_file();
            flat(all.call_flush(&mut s.store, data))
        })
    }

    /// The labels of the file `path`.
    pub fn labels(&mut self, zone: Zone, path: &str) -> Result<Vec<String>, String> {
        self.with_file(zone, path, false, |s, file| {
            let files = s.instance.squire_storage_files().file();
            flat(files.call_labels(&mut s.store, file))
        })
    }

    /// The compile cache entry for `key`, if there is one.
    pub fn cache_get(&mut self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let cache = self.instance.squire_storage_compile_cache();
        let mut entry = Vec::new();
        loop {
            match flat(cache.call_get_part(&mut self.store, key, entry.len() as u64))? {
                None => return Ok(None),
                Some(part) if part.is_empty() => return Ok(Some(entry)),
                Some(part) => entry.extend(part),
            }
        }
    }

    /// Keep `data` as the compile cache entry for `key`.
    pub fn cache_put(&mut self, key: &str, data: &[u8]) -> Result<(), String> {
        for (i, part) in data.chunks(CACHE_PART).enumerate() {
            self.cache_put_part(key, (i * CACHE_PART) as u64, part)?;
        }
        if data.is_empty() {
            self.cache_put_part(key, 0, data)?;
        }
        self.cache_put_done(key, data.len() as u64)
    }

    /// One call of the interface's `put_part`.
    pub fn cache_put_part(&mut self, key: &str, offset: u64, part: &[u8]) -> Result<(), String> {
        let cache = self.instance.squire_storage_compile_cache();
        flat(cache.call_put_part(&mut self.store, key, offset, part))
    }

    /// One call of the interface's `put_done`.
    pub fn cache_put_done(&mut self, key: &str, size: u64) -> Result<(), String> {
        let cache = self.instance.squire_storage_compile_cache();
        flat(cache.call_put_done(&mut self.store, key, size))
    }
}

/// What a call gave, its own error or that it trapped.
fn flat<T>(result: Result<Result<T, String>>) -> Result<T, String> {
    result.map_err(trapped)?
}

fn trapped(e: Error) -> String {
    format!("the store trapped: {e:?}")
}
