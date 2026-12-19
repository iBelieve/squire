//! The store: the one component that holds the disk (the storage
//! milestone).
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
//!
//! The store is trusted with labeled data (the taint and grants
//! milestone): init's graph starts it `trusted`, so it never takes on
//! labels itself, and the kernel tells it who calls it
//! (`squire:taint/caller`). It keeps labels per file instead: reading a
//! file taints the reader with the file's labels, and writing one adds
//! the writer's labels to the file. Labels starting `app:` say which app's
//! zone a file is in, not what it holds, so they taint no one.
//!
//! It also keeps the user's standing folder grants (`granted`), in the
//! system zone's `folder-grants` file: an app asks for a folder by name,
//! and gets it if the user granted it to the app, by the app's instance
//! name, which the kernel tells the store.

wit_bindgen::generate!({
    path: [
        "../../wit/console.wit",
        "../../wit/virtio.wit",
        "../../wit/block.wit",
        "../../wit/taint.wit",
        "../../wit/storage.wit",
    ],
    world: "squire:storage/store",
    generate_all,
});

use exports::squire::storage::files::{
    self, Entry, FileInfo, Guest as FilesGuest, GuestFile, GuestFolder, Kind, Version,
};
use exports::squire::storage::{compile_cache, granted, zones};
use squire::block::block_device;
use squire::console::console::print;
use squire::taint::caller;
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

/// Taint the caller with `labels`, a file's or folder's, before it gets
/// what they label: all but `app:` ones. An error, so that the caller gets
/// nothing, if the kernel will not take them.
fn taint_caller(labels: &[String]) -> Result<(), String> {
    let labels: Vec<String> = labels
        .iter()
        .filter(|l| !l.starts_with("app:"))
        .cloned()
        .collect();
    if labels.is_empty() {
        return Ok(());
    }
    caller::taint(&labels)
}

/// The labels the caller holds, which what it writes keeps.
fn caller_labels() -> Vec<String> {
    caller::labels()
}

struct Folder(Place);

struct File(Place);

impl GuestFolder for Folder {
    fn name(&self) -> Result<String, String> {
        Ok(self.0.name().into())
    }

    fn entries(&self) -> Result<Vec<Entry>, String> {
        let labels = with_store(|s| s.labels(&self.0))?;
        taint_caller(&labels)?;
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
            None if create => {
                let labels = caller_labels();
                with_store(|s| s.create_labeled_file(&place, &labels))?
            }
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

    fn labels(&self) -> Result<Vec<String>, String> {
        with_store(|s| s.labels(&self.0))
    }

    fn add_label(&self, label: String) -> Result<(), String> {
        with_store(|s| s.add_labels(&self.0, &[label])).map(drop)
    }
}

impl GuestFile for File {
    fn name(&self) -> Result<String, String> {
        Ok(self.0.name().into())
    }

    fn read(&self) -> Result<Vec<u8>, String> {
        let labels = with_store(|s| s.labels(&self.0))?;
        taint_caller(&labels)?;
        with_store(|s| s.read(&self.0, None))
    }

    fn write(&self, data: Vec<u8>) -> Result<u32, String> {
        let labels = caller_labels();
        with_store(|s| s.write_labeled(&self.0, &data, &labels))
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
        let labels = with_store(|s| s.labels(&self.0))?;
        taint_caller(&labels)?;
        with_store(|s| s.read(&self.0, Some(number)))
    }

    fn revert(&self, number: u32) -> Result<u32, String> {
        with_store(|s| s.revert(&self.0, number))
    }

    fn labels(&self) -> Result<Vec<String>, String> {
        with_store(|s| s.labels(&self.0))
    }

    fn add_label(&self, label: String) -> Result<(), String> {
        with_store(|s| s.add_labels(&self.0, &[label])).map(drop)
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

    fn grant_folder(app: String, path: String) -> Result<(), String> {
        squire_store::layout::check_app_name(&app).map_err(|e| e.0)?;
        let folder = with_store(|s| s.zone(Zone::User))?.join(&path).map_err(|e| e.0)?;
        match with_store(|s| s.kind(&folder))? {
            Some(squire_store::Kind::Folder) => {}
            Some(_) => return Err(format!("{path} is a file")),
            None => return Err(format!("there is no folder {path}")),
        }
        let mut grants = folder_grants()?;
        if grants
            .iter()
            .any(|(a, p)| *a == app && last_name(p) == folder.name())
        {
            return Err(format!("{app} has a folder called {} already", folder.name()));
        }
        if grants.len() >= MAX_FOLDER_GRANTS {
            return Err(format!("too many folder grants (at most {MAX_FOLDER_GRANTS})"));
        }
        grants.push((app, path));
        save_folder_grants(&grants)
    }

    fn revoke_folder(app: String, name: String) -> Result<(), String> {
        let mut grants = folder_grants()?;
        let before = grants.len();
        grants.retain(|(a, p)| !(*a == app && last_name(p) == name));
        if grants.len() == before {
            return Err(format!("{app} has no folder called {name}"));
        }
        save_folder_grants(&grants)
    }

    fn folder_grants() -> Result<Vec<(String, String)>, String> {
        folder_grants()
    }
}

/// The most folder grants the store keeps.
const MAX_FOLDER_GRANTS: usize = 64;

/// The system zone's file of folder grants: a line for each, the app's
/// name, a tab and the folder's path in the user's zone.
const FOLDER_GRANTS: &str = "folder-grants";

/// The last name in `path`.
fn last_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The folder grants, as [`FOLDER_GRANTS`] keeps them.
fn folder_grants() -> Result<Vec<(String, String)>, String> {
    let file = with_store(|s| s.zone(Zone::System))?
        .join(FOLDER_GRANTS)
        .map_err(|e| e.0)?;
    if with_store(|s| s.kind(&file))?.is_none() {
        return Ok(Vec::new());
    }
    let text = with_store(|s| s.read(&file, None))?;
    let text = String::from_utf8(text).map_err(|_| "the folder grants are corrupt".to_string())?;
    Ok(text
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(app, path)| (app.to_string(), path.to_string()))
        .collect())
}

fn save_folder_grants(grants: &[(String, String)]) -> Result<(), String> {
    let file = with_store(|s| s.zone(Zone::System))?
        .join(FOLDER_GRANTS)
        .map_err(|e| e.0)?;
    let text: String = grants
        .iter()
        .map(|(app, path)| format!("{app}\t{path}\n"))
        .collect();
    with_store(|s| s.write(&file, text.as_bytes())).map(drop)
}

impl granted::Guest for Component {
    fn open(name: String) -> Result<files::Folder, String> {
        let Some(app) = caller::name() else {
            return Err("only an instance has granted folders".into());
        };
        let grants = folder_grants()?;
        let Some((_, path)) = grants.iter().find(|(a, p)| *a == app && last_name(p) == name) else {
            return Err(format!("{app} was not granted a folder called {name}"));
        };
        let place = with_store(|s| s.zone(Zone::User))?.join(path).map_err(|e| e.0)?;
        match with_store(|s| s.kind(&place))? {
            Some(squire_store::Kind::Folder) => Ok(files::Folder::new(Folder(place))),
            _ => Err(format!("the folder {name} granted to {app} is gone")),
        }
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
