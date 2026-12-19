//! Squire's disk format, and the store that reads and writes it (the
//! storage milestone).
//!
//! The disk is ext4, so that independent judges can check every disk image
//! Squire writes: `e2fsck`, and Linux mounting it. ext4plus reads and
//! writes the file system; every change it makes goes through this crate's
//! block cache ([`blocks`]) and is committed through the ext4 journal
//! ([`journal`]), file contents included, so that a crash leaves each
//! change all there or not at all.
//!
//! Above ext4 sits the object layer, all of it under `/squire`:
//!
//! - `blobs/ab/abcd...`: immutable blobs, each a file named by the SHA-256
//!   of its contents, checked against it whenever it is read. Equal
//!   contents are stored once.
//! - `zones/system`, `zones/user` and `zones/apps/NAME`: the zones, ordinary
//!   directories of folders and files. A file there is a *pointer file*: a
//!   list of versions, each a blob's hash and size, the last being the
//!   file's contents. Saving a file writes a new blob and adds a line, so
//!   old versions stay (until pruning comes), and a version can be read or
//!   reverted to.
//! - Labels and other attributes in extended attributes on pointer files
//!   (`user.squire.labels`). A folder can have labels too: then the files
//!   made in it get them in place of their zone's (the taint and grants
//!   milestone: a `Contacts` folder labeled `user:contacts`). Labels are
//!   only ever added.
//! - `compile-cache`: the system zone's compiled components, plain files
//!   named by cache key, which only the kernel uses.
//! - `tmp`: blobs being written, in as many transactions as their size
//!   takes, linked into `blobs` with the pointer file's new line in one
//!   last transaction. What a crash leaves here is removed on open.
//!
//! Callers never see a path: they get a [`Place`] for a zone, and from it
//! places inside it, by relative paths with no way up.

#![no_std]

extern crate alloc;

mod blocks;
mod journal;
pub mod layout;

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use blocks::{Blocks, Shared};
use core::cell::RefCell;
use core::fmt;
use core::time::Duration;
use ext4plus::dir::Dir;
use ext4plus::error::Ext4Error;
use ext4plus::file::File;
use ext4plus::inode::{Inode, InodeCreationOptions, InodeFlags, InodeMode};
use ext4plus::{DirEntryName, Ext4, FileType, FollowSymlinks};
use layout::{Pointer, Version};

/// The most bytes of a compile cache entry one call writes: what one
/// transaction holds, so that callers waiting for the store wait for little.
pub const CACHE_PART: usize = 256 * 1024;

/// The size of a disk sector, which [`Disk`]s are read and written in.
pub const SECTOR_SIZE: usize = 512;

/// A disk: what the block driver serves.
pub trait Disk {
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

/// What went wrong, as a message for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn error(message: impl Into<String>) -> Error {
    Error(message.into())
}

fn ext4(e: Ext4Error) -> Error {
    match e {
        Ext4Error::NotFound => error("there is no such file or folder"),
        Ext4Error::AlreadyExists => error("there is something with that name already"),
        Ext4Error::NoSpace => error("the disk is full"),
        Ext4Error::NotADirectory => error("that is not a folder"),
        Ext4Error::IsADirectory => error("that is a folder"),
        other => error(format!("{other}")),
    }
}

/// A zone: who owns what is in it (see the planning doc).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Zone {
    /// The system's own: only OS components see it.
    System,
    /// The user's content: Documents, Photos, Projects.
    User,
    /// One app's private storage.
    App(String),
}

impl Zone {
    /// The labels a new file in this zone gets.
    fn labels(&self) -> Vec<String> {
        match self {
            Zone::System => vec!["system".into()],
            Zone::User => vec!["private".into()],
            Zone::App(name) => vec![format!("app:{name}")],
        }
    }
}

/// A file or folder in a zone, which may not exist yet. Only the store
/// makes them, so a place is always inside its zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    zone: Zone,
    /// Its path in the file system.
    path: String,
    /// What it is called: its last name, or the zone's name for a zone.
    name: String,
}

impl Place {
    /// What it is called, for people: its name in its folder, or the
    /// zone's name ("Documents", "hello.wasm"). Never a path.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The place `path` inside this one: names separated by `/`, with no
    /// empty name, no `.` or `..`, and no leading `/`, so it cannot lead
    /// out.
    pub fn join(&self, path: &str) -> Result<Place, Error> {
        let mut joined = self.path.clone();
        let mut name = self.name.as_str();
        for part in path.split('/') {
            layout::check_name(part)?;
            joined.push('/');
            joined.push_str(part);
            name = part;
        }
        if joined.len() > 3000 {
            return Err(error("that path is too long"));
        }
        Ok(Place {
            zone: self.zone.clone(),
            path: joined,
            name: name.into(),
        })
    }

    /// The zone it is in.
    pub fn zone(&self) -> &Zone {
        &self.zone
    }

    /// Its folder's path and its own name, unless it is a zone.
    fn split(&self) -> Option<(&str, &str)> {
        let (parent, name) = self.path.rsplit_once('/')?;
        let zone_root = zone_path(&self.zone);
        (self.path != zone_root).then_some((parent, name))
    }
}

/// What a folder lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    /// A file, with its size and how many versions it has.
    File {
        size: u64,
        versions: u32,
    },
}

/// The store: the file system on a disk, with the object layer on top.
pub struct Store {
    fs: Ext4,
    blocks: Shared,
    /// What a crash left in the journal, replayed on open.
    replayed: usize,
}

/// The extended attribute that holds a file's labels, one per line.
const LABELS: &str = "user.squire.labels";

fn zone_path(zone: &Zone) -> String {
    match zone {
        Zone::System => format!("{}/system", layout::ZONES),
        Zone::User => format!("{}/user", layout::ZONES),
        Zone::App(name) => format!("{}/{name}", layout::APPS),
    }
}

impl Store {
    /// Open the store on `disk`: replay the journal if a crash left a
    /// change in it, make the object layer's folders if they are missing,
    /// and remove what unfinished writes left behind.
    pub fn open(disk: Box<dyn Disk>) -> Result<Store, Error> {
        let (blocks, replayed) = Blocks::open(disk)?;
        let blocks = Shared(Rc::new(RefCell::new(blocks)));
        let fs = load(&blocks)?;
        let mut store = Store { fs, blocks, replayed };
        store.change(|s| {
            for dir in layout::DIRS {
                s.make_dirs(dir)?;
            }
            if !s.exists(layout::FORMAT)? {
                s.make_file(layout::FORMAT, layout::FORMAT_TEXT.as_bytes())?;
            }
            Ok(())
        })?;
        let format = store.fs.read(layout::FORMAT).map_err(ext4)?;
        if format != layout::FORMAT_TEXT.as_bytes() {
            return Err(error("the disk has a Squire store of another version"));
        }
        let leftovers = store.names(layout::TMP)?;
        for name in leftovers {
            store.change(|s| s.unlink(layout::TMP, &name))?;
        }
        Ok(store)
    }

    /// How many blocks the journal replayed: on open, what a crash cut
    /// short, and later, what a failed write did.
    pub fn replayed(&self) -> usize {
        self.replayed
    }

    /// The zone `zone`, made if it is an app's that has none yet.
    pub fn zone(&mut self, zone: Zone) -> Result<Place, Error> {
        let name = match &zone {
            Zone::System => "System".to_string(),
            Zone::User => "Files".to_string(),
            Zone::App(app) => {
                layout::check_app_name(app)?;
                app.clone()
            }
        };
        let path = zone_path(&zone);
        if let Zone::App(app) = &zone
            && !self.exists(&path)?
        {
            self.change(|s| s.mkdir(layout::APPS, app))?;
        }
        Ok(Place { zone, path, name })
    }

    /// What `place` is, if it exists.
    pub fn kind(&mut self, place: &Place) -> Result<Option<Kind>, Error> {
        self.read_only(|s| s.kind_of(&place.path))
    }

    /// The folders and files in the folder `place`, by name.
    pub fn list(&mut self, place: &Place) -> Result<Vec<Entry>, Error> {
        self.read_only(|s| {
            s.folder(&place.path)?;
            let mut entries = Vec::new();
            for name in s.names(&place.path)? {
                let path = format!("{}/{name}", place.path);
                if let Some(kind) = s.kind_of(&path)? {
                    entries.push(Entry { name, kind });
                }
            }
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(entries)
        })
    }

    /// Make the folder `place`. Its folder has to exist.
    pub fn create_folder(&mut self, place: &Place) -> Result<(), Error> {
        let (parent, name) = place.split().ok_or_else(|| error("a zone exists already"))?;
        self.change(|s| {
            s.folder(parent)?;
            s.mkdir(parent, name)
        })
    }

    /// Make the file `place`, empty, with the labels a new file there
    /// gets (see [`Store::labels`]). Its folder has to exist.
    pub fn create_file(&mut self, place: &Place) -> Result<(), Error> {
        self.create_labeled_file(place, &[])
    }

    /// Like [`Store::create_file`], with `extra` labels too.
    pub fn create_labeled_file(&mut self, place: &Place, extra: &[String]) -> Result<(), Error> {
        let (parent, _) = place.split().ok_or_else(|| error("a zone is a folder"))?;
        layout::check_labels(extra)?;
        self.change(|s| {
            s.folder(parent)?;
            if s.exists(&place.path)? {
                return Err(error("there is something with that name already"));
            }
            s.new_pointer(place, extra)
        })
    }

    /// The labels of the file or folder `place`. A file has its labels
    /// from when it was made, and those added since. A folder has only
    /// those added to it: a file made in it gets them, and those of the
    /// folders around it in its zone, or its zone's labels if they have
    /// none.
    pub fn labels(&mut self, place: &Place) -> Result<Vec<String>, Error> {
        self.read_only(|s| {
            if s.kind_of(&place.path)?.is_none() {
                return Err(error("there is no such file or folder"));
            }
            s.labels_of(&place.path)
        })
    }

    /// Add `labels` to the file or folder `place`. Labels are never taken
    /// away: that would release what they keep in.
    pub fn add_labels(&mut self, place: &Place, labels: &[String]) -> Result<Vec<String>, Error> {
        layout::check_labels(labels)?;
        self.change(|s| {
            if s.kind_of(&place.path)?.is_none() {
                return Err(error("there is no such file or folder"));
            }
            s.add_labels_at(&place.path, labels)
        })
    }

    /// The file `place`'s versions, oldest first.
    pub fn versions(&mut self, place: &Place) -> Result<Vec<Version>, Error> {
        self.read_only(|s| Ok(s.pointer(&place.path)?.versions))
    }

    /// The contents of the file `place`: its latest version, or version
    /// `version` (counting from 1). Checked against its hash.
    pub fn read(&mut self, place: &Place, version: Option<u32>) -> Result<Vec<u8>, Error> {
        self.read_only(|s| {
            let pointer = s.pointer(&place.path)?;
            let Some(v) = (match version {
                None => pointer.versions.last(),
                Some(n) => pointer.versions.get((n as usize).wrapping_sub(1)),
            }) else {
                return match version {
                    None => Ok(Vec::new()),
                    Some(n) => Err(error(format!("the file has no version {n}"))),
                };
            };
            s.read_blob(v)
        })
    }

    /// Save `data` as the newest version of the file `place`, made if it
    /// does not exist. Returns the version's number. If the store fails
    /// halfway, the file is as it was.
    pub fn write(&mut self, place: &Place, data: &[u8]) -> Result<u32, Error> {
        self.write_labeled(place, data, &[])
    }

    /// Like [`Store::write`], adding `extra` to the file's labels: the
    /// labels of the data, which the file keeps from then on.
    pub fn write_labeled(&mut self, place: &Place, data: &[u8], extra: &[String]) -> Result<u32, Error> {
        let (parent, _) = place.split().ok_or_else(|| error("a zone is a folder"))?;
        layout::check_labels(extra)?;
        // Check first, so that nothing is written for a write that fails.
        let new = self.read_only(|s| {
            s.folder(parent)?;
            match s.kind_of(&place.path)? {
                None => Ok(true),
                Some(Kind::Folder) => Err(error("that is a folder")),
                Some(Kind::File { .. }) => Ok(false),
            }
        })?;
        let version = Version::of(data);
        self.put_blob(&version, data, |s| {
            if new {
                s.new_pointer(place, extra)?;
            } else if !extra.is_empty() {
                s.add_labels_at(&place.path, extra)?;
            }
            let mut pointer = s.pointer(&place.path)?;
            pointer.versions.push(version.clone());
            s.replace_contents(&place.path, pointer.to_text().as_bytes())?;
            Ok(pointer.versions.len() as u32)
        })
    }

    /// Make version `version` of the file `place` its newest again, as a
    /// new version. Returns the new version's number.
    pub fn revert(&mut self, place: &Place, version: u32) -> Result<u32, Error> {
        self.change(|s| {
            let mut pointer = s.pointer(&place.path)?;
            let Some(old) = pointer.versions.get((version as usize).wrapping_sub(1)).cloned() else {
                return Err(error(format!("the file has no version {version}")));
            };
            pointer.versions.push(old);
            s.replace_contents(&place.path, pointer.to_text().as_bytes())?;
            Ok(pointer.versions.len() as u32)
        })
    }

    /// Remove the file or empty folder `place`. A file's versions stay in
    /// their blobs until pruning comes.
    pub fn remove(&mut self, place: &Place) -> Result<(), Error> {
        let (parent, name) = place.split().ok_or_else(|| error("a zone cannot be removed"))?;
        self.change(|s| match s.kind_of(&place.path)? {
            None => Err(error("there is no such file or folder")),
            Some(Kind::File { .. }) => s.unlink(parent, name),
            Some(Kind::Folder) => s.rmdir(parent, name),
        })
    }

    /// Move the file `from` to `to`, in the same zone. Folders cannot move
    /// yet.
    pub fn rename(&mut self, from: &Place, to: &Place) -> Result<(), Error> {
        let (Some((from_dir, from_name)), Some((to_dir, to_name))) = (from.split(), to.split()) else {
            return Err(error("a zone cannot move"));
        };
        if from.zone != to.zone {
            return Err(error("a file cannot move to another zone"));
        }
        self.change(|s| {
            match s.kind_of(&from.path)? {
                None => return Err(error("there is no such file")),
                Some(Kind::Folder) => return Err(error("folders cannot move yet")),
                Some(Kind::File { .. }) => {}
            }
            s.folder(to_dir)?;
            if s.exists(&to.path)? {
                return Err(error("there is something with that name already"));
            }
            s.relink(from_dir, from_name, to_dir, to_name)
        })
    }

    /// The compile cache entry for `key`, if there is one.
    pub fn cache_get(&mut self, key: &str) -> Result<Option<Vec<u8>>, Error> {
        layout::check_cache_key(key)?;
        let path = format!("{}/{key}", layout::CACHE);
        self.read_only(|s| match s.exists(&path)? {
            true => s.fs.read(path.as_str()).map(Some).map_err(ext4),
            false => Ok(None),
        })
    }

    /// Keep `data` as the compile cache entry for `key`, in place of the
    /// one it had.
    pub fn cache_put(&mut self, key: &str, data: &[u8]) -> Result<(), Error> {
        let mut offset = 0;
        for part in data.chunks(CACHE_PART) {
            self.cache_put_part(key, offset, part)?;
            offset += part.len() as u64;
        }
        if data.is_empty() {
            self.cache_put_part(key, 0, data)?;
        }
        self.cache_put_done(key, data.len() as u64)
    }

    /// Write `part` (at most [`CACHE_PART`] bytes) at byte `offset` of a
    /// new compile cache entry for `key`, in one transaction. Parts come in
    /// order; offset 0 starts the entry afresh. The entry is not there for
    /// [`Store::cache_get`] until [`Store::cache_put_done`].
    pub fn cache_put_part(&mut self, key: &str, offset: u64, part: &[u8]) -> Result<(), Error> {
        layout::check_cache_key(key)?;
        if part.len() > CACHE_PART {
            return Err(error("a part of a compile cache entry is at most 256 KiB"));
        }
        let tmp = format!("{}/cache-{key}", layout::TMP);
        self.change(|s| {
            if offset == 0 {
                if s.exists(&tmp)? {
                    s.unlink(layout::TMP, &format!("cache-{key}"))?;
                }
                return s.make_file(&tmp, part);
            }
            if !s.exists(&tmp)? {
                return Err(error("that entry was not started"));
            }
            if s.fs.symlink_metadata(tmp.as_str()).map_err(ext4)?.len() != offset {
                return Err(error("the parts of an entry come in order"));
            }
            let inode = s.inode(&tmp)?;
            let mut file = File::open_inode(&s.fs, inode).map_err(ext4)?;
            file.seek_to(offset).map_err(ext4)?;
            write_all(&mut file, part)
        })
    }

    /// Keep the compile cache entry for `key` whose parts were put, `size`
    /// bytes, in place of the entry it had.
    pub fn cache_put_done(&mut self, key: &str, size: u64) -> Result<(), Error> {
        layout::check_cache_key(key)?;
        let tmp = format!("cache-{key}");
        self.change(|s| {
            let path = format!("{}/{tmp}", layout::TMP);
            if !s.exists(&path)? || s.fs.symlink_metadata(path.as_str()).map_err(ext4)?.len() != size {
                return Err(error("that entry is not all there"));
            }
            if s.exists(&format!("{}/{key}", layout::CACHE))? {
                s.unlink(layout::CACHE, key)?;
            }
            s.relink(layout::TMP, &tmp, layout::CACHE, key)
        })?;
        self.prune_cache(key)
    }

    /// The most bytes the compile cache keeps: a quarter of the disk.
    fn cache_limit(&self) -> u64 {
        let blocks = self.blocks.0.borrow();
        blocks.blocks() * blocks.block_size() as u64 / 4
    }

    /// Remove compile cache entries other than `keep` while the cache is
    /// over [`Store::cache_limit`]. Entries are named by hash, so which go
    /// is as good as random; the disk keeps no times to go by. Entries no
    /// compiler will use again (another boot image's, or an old
    /// version's) go this way too.
    fn prune_cache(&mut self, keep: &str) -> Result<(), Error> {
        let limit = self.cache_limit();
        let mut entries = Vec::new();
        let mut total = 0;
        for name in self.names(layout::CACHE)? {
            let path = format!("{}/{name}", layout::CACHE);
            let size = self.fs.symlink_metadata(path.as_str()).map_err(ext4)?.len();
            total += size;
            if name != keep {
                entries.push((name, size));
            }
        }
        for (name, size) in entries {
            if total <= limit {
                break;
            }
            self.change(|s| s.unlink(layout::CACHE, &name))?;
            total -= size;
        }
        Ok(())
    }

    // The rest works on file system paths, inside a transaction or not.

    /// Run `f` as one transaction: commit what it changed if it succeeds,
    /// forget it if it fails.
    fn change<T>(&mut self, f: impl FnOnce(&mut Store) -> Result<T, Error>) -> Result<T, Error> {
        self.heal()?;
        let result = f(self);
        let committed = match &result {
            Ok(_) => self.blocks.0.borrow_mut().commit(),
            Err(_) => {
                self.blocks.0.borrow_mut().abort();
                Ok(())
            }
        };
        if result.is_err() || committed.is_err() {
            // ext4plus keeps the superblock and group descriptors in
            // memory: read them again as the disk has them, replaying the
            // journal first if the commit failed partway. If that fails
            // too, the next call tries again: the old copies must never
            // be written.
            let broken = self.blocks.0.borrow().broken();
            let reloaded = match broken {
                true => self.heal(),
                false => load(&self.blocks).map(|fs| self.fs = fs),
            };
            if reloaded.is_err() {
                self.blocks.0.borrow_mut().set_broken();
            }
        }
        committed?;
        result
    }

    /// If a commit failed partway, open the file system again: replay
    /// the journal and read ext4plus's copies again.
    fn heal(&mut self) -> Result<(), Error> {
        if !self.blocks.0.borrow().broken() {
            return Ok(());
        }
        let replayed = self.blocks.0.borrow_mut().reopen()?;
        self.replayed += replayed;
        match load(&self.blocks) {
            Ok(fs) => {
                self.fs = fs;
                Ok(())
            }
            Err(e) => {
                self.blocks.0.borrow_mut().set_broken();
                Err(e)
            }
        }
    }

    /// Run `f`, which changes nothing.
    fn read_only<T>(&mut self, f: impl FnOnce(&mut Store) -> Result<T, Error>) -> Result<T, Error> {
        self.heal()?;
        let result = f(self);
        let changed = self.blocks.0.borrow().changed();
        self.blocks.0.borrow_mut().abort();
        if changed > 0 {
            self.fs = load(&self.blocks)?;
        }
        result
    }

    fn exists(&self, path: &str) -> Result<bool, Error> {
        self.fs.exists(path).map_err(ext4)
    }

    fn kind_of(&self, path: &str) -> Result<Option<Kind>, Error> {
        if !self.exists(path)? {
            return Ok(None);
        }
        let metadata = self.fs.symlink_metadata(path).map_err(ext4)?;
        if metadata.is_dir() {
            return Ok(Some(Kind::Folder));
        }
        let pointer = self.pointer(path)?;
        Ok(Some(Kind::File {
            size: pointer.versions.last().map_or(0, |v| v.size),
            versions: pointer.versions.len() as u32,
        }))
    }

    /// Fail unless `path` is a folder.
    fn folder(&self, path: &str) -> Result<(), Error> {
        match self.fs.symlink_metadata(path) {
            Ok(m) if m.is_dir() => Ok(()),
            Ok(_) => Err(error("that is not a folder")),
            Err(Ext4Error::NotFound) => Err(error("there is no such folder")),
            Err(e) => Err(ext4(e)),
        }
    }

    fn pointer(&self, path: &str) -> Result<Pointer, Error> {
        let metadata = match self.fs.symlink_metadata(path) {
            Ok(m) => m,
            Err(Ext4Error::NotFound) => return Err(error("there is no such file")),
            Err(e) => return Err(ext4(e)),
        };
        if metadata.is_dir() {
            return Err(error("that is a folder"));
        }
        let text = self.fs.read(path).map_err(ext4)?;
        Pointer::parse(&text)
    }

    /// The names in the folder `path`, without `.` and `..`.
    fn names(&self, path: &str) -> Result<Vec<String>, Error> {
        let mut names = Vec::new();
        for entry in self.fs.read_dir(path).map_err(ext4)? {
            let entry = entry.map_err(ext4)?;
            let name = entry.file_name();
            let name = name
                .as_str()
                .map_err(|_| error("a name on the disk is not UTF-8"))?;
            if name != "." && name != ".." {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    fn dir(&self, path: &str) -> Result<Dir, Error> {
        let inode = self
            .fs
            .path_to_inode(
                path.try_into().map_err(|_| error("a bad path"))?,
                FollowSymlinks::ExcludeFinalComponent,
            )
            .map_err(ext4)?;
        Dir::open_inode(&self.fs, inode).map_err(ext4)
    }

    fn inode(&self, path: &str) -> Result<Inode, Error> {
        self.fs
            .path_to_inode(
                path.try_into().map_err(|_| error("a bad path"))?,
                FollowSymlinks::ExcludeFinalComponent,
            )
            .map_err(ext4)
    }

    /// Make every folder of the absolute path `path` that is missing.
    fn make_dirs(&mut self, path: &str) -> Result<(), Error> {
        let mut at = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let parent = if at.is_empty() {
                "/".to_string()
            } else {
                at.clone()
            };
            at.push('/');
            at.push_str(part);
            if !self.exists(&at)? {
                self.mkdir(&parent, part)?;
            }
        }
        Ok(())
    }

    fn mkdir(&mut self, parent: &str, name: &str) -> Result<(), Error> {
        let mut dir = self.dir(parent)?;
        let inode = self
            .fs
            .create_inode(options(FileType::Directory, 0o755))
            .map_err(ext4)?;
        let mut new = Dir::init(self.fs.clone(), inode, dir.inode().index).map_err(ext4)?;
        dir.link(entry_name(name)?, new.inode_mut()).map_err(ext4)
    }

    /// Make the pointer file for the new file `place`, with no versions,
    /// the labels of the folders it is in (up to its zone), or its zone's
    /// if they have none, and `extra`.
    fn new_pointer(&mut self, place: &Place, extra: &[String]) -> Result<(), Error> {
        let mut labels = Vec::new();
        let zone_root = zone_path(&place.zone);
        let mut folder = place.path.as_str();
        while let Some((parent, _)) = folder.rsplit_once('/') {
            if parent.len() < zone_root.len() {
                break;
            }
            labels.extend(self.labels_of(parent)?);
            folder = parent;
        }
        if labels.is_empty() {
            labels = place.zone.labels();
        }
        labels.extend(extra.iter().cloned());
        labels.sort();
        labels.dedup();
        self.make_file(&place.path, Pointer::default().to_text().as_bytes())?;
        self.set_labels(&place.path, &labels)
    }

    /// The labels on the file or folder at `path`, which exists.
    fn labels_of(&self, path: &str) -> Result<Vec<String>, Error> {
        let labels = self.fs.get_xattr(path, LABELS).map_err(ext4)?.unwrap_or_default();
        let labels = String::from_utf8(labels).map_err(|_| error("labels are corrupt"))?;
        Ok(labels.lines().map(String::from).collect())
    }

    /// Add `labels` to those on the file or folder at `path`, which
    /// exists, and return them all.
    fn add_labels_at(&mut self, path: &str, labels: &[String]) -> Result<Vec<String>, Error> {
        let mut all = self.labels_of(path)?;
        all.extend(labels.iter().cloned());
        all.sort();
        all.dedup();
        self.set_labels(path, &all)?;
        Ok(all)
    }

    fn set_labels(&mut self, path: &str, labels: &[String]) -> Result<(), Error> {
        if labels.len() > layout::MAX_LABELS {
            return Err(error(format!(
                "a file or folder has at most {} labels",
                layout::MAX_LABELS
            )));
        }
        self.fs
            .set_xattr(path, LABELS, labels.join("\n").as_bytes())
            .map_err(ext4)
    }

    /// Make the file `path` with `data` in it.
    fn make_file(&mut self, path: &str, data: &[u8]) -> Result<(), Error> {
        let (parent, name) = path.rsplit_once('/').ok_or_else(|| error("a bad path"))?;
        let parent = if parent.is_empty() { "/" } else { parent };
        let mut dir = self.dir(parent)?;
        let mut inode = self
            .fs
            .create_inode(options(FileType::Regular, 0o644))
            .map_err(ext4)?;
        dir.link(entry_name(name)?, &mut inode).map_err(ext4)?;
        let mut file = File::open_inode(&self.fs, inode).map_err(ext4)?;
        write_all(&mut file, data)
    }

    /// Replace the contents of the small file `path` with `data`.
    fn replace_contents(&mut self, path: &str, data: &[u8]) -> Result<(), Error> {
        let inode = self.inode(path)?;
        let mut file = File::open_inode(&self.fs, inode).map_err(ext4)?;
        // Appending is the usual case: write only what is new.
        let old = self.fs.read(path).map_err(ext4)?;
        if data.starts_with(&old) {
            file.seek_to(old.len() as u64).map_err(ext4)?;
            return write_all(&mut file, &data[old.len()..]);
        }
        file.truncate(0).map_err(ext4)?;
        file.seek_to(0).map_err(ext4)?;
        write_all(&mut file, data)
    }

    fn unlink(&mut self, parent: &str, name: &str) -> Result<(), Error> {
        let mut dir = self.dir(parent)?;
        let name = entry_name(name)?;
        let inode = dir.get_entry(name).map_err(ext4)?;
        dir.unlink(name, inode).map_err(ext4).map(drop)
    }

    /// Remove the empty folder `name` from `parent`.
    fn rmdir(&mut self, parent: &str, name: &str) -> Result<(), Error> {
        let path = format!("{parent}/{name}");
        if !self.names(&path)?.is_empty() {
            return Err(error("the folder is not empty"));
        }
        let mut dir = self.dir(parent)?;
        let entry = entry_name(name)?;
        let mut inode = dir.get_entry(entry).map_err(ext4)?;
        // ext4plus removes an inode when its last link goes; a folder has
        // two (its name, and its own `.`).
        inode.set_links_count(1);
        inode.write(&self.fs).map_err(ext4)?;
        dir.unlink(entry, inode).map_err(ext4)?;
        // Its `..` linked to the parent.
        let mut dir = self.dir(parent)?;
        let links = dir.inode().links_count();
        dir.inode_mut().set_links_count(links.saturating_sub(1));
        dir.inode_mut().write(&self.fs).map_err(ext4)
    }

    /// Give the file `from_dir/from_name` the name `to_dir/to_name`
    /// instead.
    fn relink(&mut self, from_dir: &str, from_name: &str, to_dir: &str, to_name: &str) -> Result<(), Error> {
        let from = entry_name(from_name)?;
        let to = entry_name(to_name)?;
        let mut source = self.dir(from_dir)?;
        let mut inode = source.get_entry(from).map_err(ext4)?;
        if from_dir == to_dir {
            source.link(to, &mut inode).map_err(ext4)?;
        } else {
            self.dir(to_dir)?.link(to, &mut inode).map_err(ext4)?;
        }
        source.unlink(from, inode).map_err(ext4).map(drop)
    }

    /// Write `data` to `tmp/NAME`, in as many transactions as it takes.
    fn write_tmp(&mut self, name: &str, data: &[u8]) -> Result<(), Error> {
        let path = format!("{}/{name}", layout::TMP);
        let chunk = self.chunk();
        self.change(|s| {
            if s.exists(&path)? {
                s.unlink(layout::TMP, name)?;
            }
            s.make_file(&path, &data[..data.len().min(chunk)])
        })?;
        let mut done = data.len().min(chunk);
        while done < data.len() {
            let n = (data.len() - done).min(chunk);
            self.change(|s| {
                let inode = s.inode(&path)?;
                let mut file = File::open_inode(&s.fs, inode).map_err(ext4)?;
                file.seek_to(done as u64).map_err(ext4)?;
                write_all(&mut file, &data[done..done + n])
            })?;
            done += n;
        }
        Ok(())
    }

    /// How many bytes of a file to write in one transaction: half of what
    /// the journal holds, leaving room for the metadata that goes with
    /// them, at most 1 MiB.
    fn chunk(&self) -> usize {
        let blocks = self.blocks.0.borrow();
        (blocks.capacity() / 2 * blocks.block_size()).min(1 << 20)
    }

    /// Make sure the blob for `version` is there, with `data` in it, and
    /// then run `then` in the transaction that links a new blob in.
    fn put_blob<T>(
        &mut self,
        version: &Version,
        data: &[u8],
        then: impl FnOnce(&mut Store) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let (fan, path) = layout::blob_path(&version.hash);
        if self.read_only(|s| s.exists(&path))? {
            return self.change(then);
        }
        self.write_tmp(&version.hash, data)?;
        self.change(|s| {
            if !s.exists(&fan)? {
                s.mkdir(layout::BLOBS, &version.hash[..2])?;
            }
            s.relink(layout::TMP, &version.hash, &fan, &version.hash)?;
            then(s)
        })
    }

    fn read_blob(&self, version: &Version) -> Result<Vec<u8>, Error> {
        let (_, path) = layout::blob_path(&version.hash);
        let data = match self.fs.read(path.as_str()) {
            Ok(data) => data,
            Err(Ext4Error::NotFound) => return Err(error("a version of the file is missing its contents")),
            Err(e) => return Err(ext4(e)),
        };
        if Version::of(&data) != *version {
            return Err(error(
                "a version of the file does not match its hash: the disk is corrupt",
            ));
        }
        Ok(data)
    }
}

/// Load ext4plus on `blocks`.
fn load(blocks: &Shared) -> Result<Ext4, Error> {
    Ext4::load_with_writer(Box::new(blocks.clone()), Some(Box::new(blocks.clone()))).map_err(ext4)
}

fn options(file_type: FileType, mode: u16) -> InodeCreationOptions {
    let kind = match file_type {
        FileType::Directory => InodeMode::S_IFDIR,
        _ => InodeMode::S_IFREG,
    };
    InodeCreationOptions {
        file_type,
        mode: kind | InodeMode::from_bits_truncate(mode),
        uid: 0,
        gid: 0,
        // Squire has no wall clock yet.
        time: Duration::ZERO,
        flags: InodeFlags::empty(),
    }
}

fn entry_name(name: &str) -> Result<DirEntryName<'_>, Error> {
    DirEntryName::try_from(name.as_bytes()).map_err(|_| error("a bad name"))
}

fn write_all(file: &mut File, mut data: &[u8]) -> Result<(), Error> {
    while !data.is_empty() {
        let n = file.write_bytes(data).map_err(ext4)?;
        if n == 0 {
            return Err(error("the disk is full"));
        }
        data = &data[n..];
    }
    Ok(())
}
