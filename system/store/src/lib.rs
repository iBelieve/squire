//! The store: the one component that holds the disk.
//!
//! It is in the `squire:storage/store` world (`wit/storage.wit`): it gets
//! the console and a block device, which init's graph links to the virtio
//! block driver, and serves folders, files and the compile cache. The disk
//! format and the object layer are the `squire-store` crate; this is the
//! glue between it and the component model.
//!
//! A folder or file handle is a place in a zone: handles never name their
//! parent, so what someone was handed is all they can reach. The disk is
//! opened on first use, replaying its journal if a crash left a change in
//! it.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/virtio.wit",
        "../../wit/usb.wit",
        "../../wit/gen/squire-block.wit",
        "../../wit/storage.wit",
    ],
    world: "squire:storage/store",
    generate_all,
});

// Without a disk, its calls return errors.
squire_optional::imports!("squire:block/block-device@0.1.0");

use exports::squire::storage::files::{
    self, Entry, FileInfo, Guest as FilesGuest, GuestFile, GuestFolder, Kind, Version,
};
use exports::squire::storage::{compile_cache, zones};
use squire::block::block_device;
use squire::console::console::print;
use squire_store::{Disk, Place, SECTOR_SIZE, Store, Zone};
use std::cell::RefCell;

/// The most sectors the block driver moves in one call.
const MAX_SECTORS: usize = 128;

/// The disk, through the block driver.
struct BlockDisk {
    sectors: u64,
}

impl Disk for BlockDisk {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        for (i, chunk) in buf.chunks_mut(MAX_SECTORS * SECTOR_SIZE).enumerate() {
            let at = sector + (i * MAX_SECTORS) as u64;
            let data = block_device::read(at, (chunk.len() / SECTOR_SIZE) as u32)?;
            if data.len() != chunk.len() {
                return Err("the block driver returned the wrong amount".into());
            }
            chunk.copy_from_slice(&data);
        }
        Ok(())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        for (i, chunk) in data.chunks(MAX_SECTORS * SECTOR_SIZE).enumerate() {
            block_device::write(sector + (i * MAX_SECTORS) as u64, chunk)?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        block_device::flush()
    }
}

thread_local! {
    static STORE: RefCell<Option<Store>> = const { RefCell::new(None) };
}

/// Run `f` on the store, opening the disk on first use.
fn with_store<T>(f: impl FnOnce(&mut Store) -> Result<T, squire_store::Error>) -> Result<T, String> {
    STORE.with(|store| {
        let mut store = store.borrow_mut();
        if store.is_none() {
            let sectors = block_device::sectors()?;
            let opened = Store::open(Box::new(BlockDisk { sectors }))
                .map_err(|e| format!("cannot open the disk: {e}"))?;
            match opened.replayed() {
                0 => print(&format!("opened the disk ({} MiB)", sectors / 2048)),
                n => print(&format!(
                    "opened the disk ({} MiB), and finished a change a crash cut short ({n} blocks)",
                    sectors / 2048
                )),
            }
            *store = Some(opened);
        }
        f(store.as_mut().expect("opened above")).map_err(|e| e.0)
    })
}

struct Folder(Place);

struct File(Place);

impl GuestFolder for Folder {
    fn name(&self) -> Result<String, String> {
        Ok(self.0.name().into())
    }

    fn entries(&self) -> Result<Vec<Entry>, String> {
        let entries = with_store(|s| s.list(&self.0))?;
        Ok(entries
            .into_iter()
            .map(|e| Entry {
                name: e.name,
                kind: match e.kind {
                    squire_store::Kind::Folder => Kind::Folder,
                    squire_store::Kind::File { size, versions } => Kind::File(FileInfo { size, versions }),
                },
            })
            .collect())
    }

    fn open_folder(&self, path: String) -> Result<files::Folder, String> {
        let place = self.0.join(&path).map_err(|e| e.0)?;
        match with_store(|s| s.kind(&place))? {
            Some(squire_store::Kind::Folder) => Ok(files::Folder::new(Folder(place))),
            Some(_) => Err(format!("{path} is a file")),
            None => Err(format!("there is no folder {path}")),
        }
    }

    fn create_folder(&self, path: String) -> Result<files::Folder, String> {
        let place = self.0.join(&path).map_err(|e| e.0)?;
        with_store(|s| s.create_folder(&place))?;
        Ok(files::Folder::new(Folder(place)))
    }

    fn open_file(&self, path: String, create: bool) -> Result<files::File, String> {
        let place = self.0.join(&path).map_err(|e| e.0)?;
        match with_store(|s| s.kind(&place))? {
            Some(squire_store::Kind::File { .. }) => {}
            Some(squire_store::Kind::Folder) => return Err(format!("{path} is a folder")),
            None if create => with_store(|s| s.create_file(&place))?,
            None => return Err(format!("there is no file {path}")),
        }
        Ok(files::File::new(File(place)))
    }

    fn remove(&self, path: String) -> Result<(), String> {
        let place = self.0.join(&path).map_err(|e| e.0)?;
        with_store(|s| s.remove(&place))
    }

    fn rename(&self, from: String, to: String) -> Result<(), String> {
        let from = self.0.join(&from).map_err(|e| e.0)?;
        let to = self.0.join(&to).map_err(|e| e.0)?;
        with_store(|s| s.rename(&from, &to))
    }
}

impl GuestFile for File {
    fn name(&self) -> Result<String, String> {
        Ok(self.0.name().into())
    }

    fn read(&self) -> Result<Vec<u8>, String> {
        with_store(|s| s.read(&self.0, None))
    }

    fn write(&self, data: Vec<u8>) -> Result<u32, String> {
        with_store(|s| s.write(&self.0, &data))
    }

    fn versions(&self) -> Result<Vec<Version>, String> {
        let versions = with_store(|s| s.versions(&self.0))?;
        Ok(versions
            .into_iter()
            .enumerate()
            .map(|(i, v)| Version {
                number: i as u32 + 1,
                size: v.size,
                hash: v.hash,
            })
            .collect())
    }

    fn read_version(&self, number: u32) -> Result<Vec<u8>, String> {
        with_store(|s| s.read(&self.0, Some(number)))
    }

    fn revert(&self, number: u32) -> Result<u32, String> {
        with_store(|s| s.revert(&self.0, number))
    }

    fn labels(&self) -> Result<Vec<String>, String> {
        with_store(|s| s.labels(&self.0))
    }
}

struct Component;

impl FilesGuest for Component {
    type Folder = Folder;
    type File = File;
}

impl zones::Guest for Component {
    fn system() -> Result<files::Folder, String> {
        zone(Zone::System)
    }

    fn user() -> Result<files::Folder, String> {
        zone(Zone::User)
    }

    fn app(name: String) -> Result<files::Folder, String> {
        zone(Zone::App(name))
    }
}

fn zone(zone: Zone) -> Result<files::Folder, String> {
    let place = with_store(|s| s.zone(zone))?;
    Ok(files::Folder::new(Folder(place)))
}

impl compile_cache::Guest for Component {
    fn get(key: String) -> Result<Option<Vec<u8>>, String> {
        with_store(|s| s.cache_get(&key))
    }

    fn put_part(key: String, offset: u64, part: Vec<u8>) -> Result<(), String> {
        with_store(|s| s.cache_put_part(&key, offset, &part))
    }

    fn put_done(key: String, size: u64) -> Result<(), String> {
        with_store(|s| s.cache_put_done(&key, size))
    }
}

export!(Component);
