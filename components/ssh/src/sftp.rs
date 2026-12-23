//! Copying files: the SFTP protocol, version 3, which `scp` and `sftp` speak
//! (draft-ietf-secsh-filexfer-02).
//!
//! It serves the store's zones: `/user` and `/system`, as the shell's `zone`
//! does. A path that does not start with `/` is in `/user`. The apps' zones
//! are not there, since asking for one makes it.
//!
//! The store saves a file whole, as a new version. What a client writes is
//! kept here until it closes the file, or, once that is more than
//! [`MAX_KEPT`], passed on to the store as it comes. The store keeps none of it
//! unless the client closes the file: if the connection ends before, the file
//! stays as it was.
//!
//! The same goes for reading: a larger file comes from the store as it is
//! read. So clients can go back and forth in small files, but have to take
//! and give large ones in order, as `scp` and `sftp` do.
//!
//! Clients see when the store's files and folders last changed. A file with
//! changes that are not saved yet has no date: it gets one from the store.

use std::cell::Cell;
use std::rc::Rc;

/// The longest message to take. Clients send 32 KiB of a file at a time.
const MAX_MESSAGE: usize = 256 * 1024;

/// The most bytes of a file to answer with at a time: what OpenSSH's server
/// gives. A client that gets fewer than it asked for asks for the rest, which
/// is out of order if it has asked for more meanwhile.
const MAX_READ: usize = 255 * 1024;

/// The most files and folders a client can have open.
const MAX_OPEN: usize = 16;

/// The most bytes of an open file to keep.
const MAX_KEPT: u64 = 1024 * 1024;

/// The most bytes of open files to keep, of all clients together.
pub const MAX_HELD: usize = 16 * 1024 * 1024;

/// The entries of a folder to answer with at a time.
const MAX_ENTRIES: usize = 100;

/// Where files are: the store, or a stand-in for tests. A path is the names
/// in it, the zone's first, and is never empty.
pub trait Files {
    type Reading: Reading;
    type Saving: Saving;

    /// The time, in seconds since 1970.
    fn now(&self) -> u64;
    fn entries(&self, path: &[String]) -> Result<Vec<Entry>, String>;
    async fn read(&self, path: &[String]) -> Result<Self::Reading, String>;
    /// Start to save the file `path`.
    fn save(&self, path: &[String]) -> Result<Self::Saving, String>;
    fn make_folder(&self, path: &[String]) -> Result<(), String>;
    fn remove(&self, path: &[String]) -> Result<(), String>;
    fn rename(&self, from: &[String], to: &[String]) -> Result<(), String>;
}

/// A file's contents as they come.
pub trait Reading {
    /// The next part, or None at the end.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, String>;
}

/// A file as it is saved. Dropping it leaves the file as it was.
pub trait Saving {
    async fn add(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    /// Save what was added as the file.
    async fn finish(self) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    /// A file's size, or None for a folder.
    pub size: Option<u64>,
    /// When it last changed, in seconds since 1970, if that is known.
    pub modified: Option<u64>,
}

impl Entry {
    /// `/`, or a zone: the store has no dates for them.
    fn top(name: &str) -> Entry {
        Entry {
            name: name.into(),
            size: None,
            modified: None,
        }
    }
}

const ZONES: [&str; 2] = ["system", "user"];

const OPEN_READ: u32 = 1;
const OPEN_WRITE: u32 = 2;
const OPEN_APPEND: u32 = 4;
const OPEN_CREATE: u32 = 8;
const OPEN_TRUNCATE: u32 = 0x10;
const OPEN_EXCLUSIVE: u32 = 0x20;

const STATUS_OK: u32 = 0;
const STATUS_END: u32 = 1;
const STATUS_NO_FILE: u32 = 2;
const STATUS_FAILURE: u32 = 4;
const STATUS_BAD_MESSAGE: u32 = 5;
const STATUS_UNSUPPORTED: u32 = 8;

const ATTRIBUTE_SIZE: u32 = 1;
const ATTRIBUTE_PERMISSIONS: u32 = 4;
const ATTRIBUTE_TIMES: u32 = 8;

/// What went wrong with a request: a status, and a message for people.
type Failure = (u32, String);

fn failure(message: impl Into<String>) -> Failure {
    (STATUS_FAILURE, message.into())
}

fn no_part() -> Failure {
    failure("too big: over 1 MiB, only a whole file can be written, in order")
}

fn no_file() -> Failure {
    (STATUS_NO_FILE, "No such file or folder".into())
}

enum Handle<F: Files> {
    File(File<F::Saving>),
    Large(Large<F::Reading>),
    Folder {
        modified: Option<u64>,
        entries: Vec<Entry>,
        /// How many were answered with.
        given: usize,
    },
}

/// An open file.
struct File<S> {
    /// Where to save it: it moves with the file, and is None once that is
    /// removed.
    path: Option<Vec<String>>,
    /// Its contents, after the first `passed_on` bytes.
    data: Vec<u8>,
    passed_on: u64,
    /// Where those went.
    saving: Option<S>,
    writes: bool,
    /// Whether all that is written goes to its end.
    appends: bool,
    /// The size of what was there, if that was too large to keep. The new
    /// contents have to take the place of all of it.
    old_size: u64,
    /// When what was there last changed.
    modified: Option<u64>,
    /// Whether it has to be saved.
    is_changed: bool,
    /// Whether some of what was written is missing: then the file stays as it
    /// was.
    is_broken: bool,
}

impl<S> File<S> {
    /// Where what is known of its contents ends.
    fn end(&self) -> u64 {
        self.passed_on + self.data.len() as u64
    }

    fn size(&self) -> u64 {
        self.end().max(self.old_size)
    }

    /// When it last changed: nobody knows before it is saved.
    fn modified(&self) -> Option<u64> {
        self.modified.filter(|_| !self.is_changed)
    }

    /// Whether some of what was there, and was not kept, is still in it.
    fn has_old_rest(&self) -> bool {
        self.old_size > self.end()
    }

    /// Where byte `offset` of the file is in `data`, or would be.
    fn place(&self, offset: u64) -> Result<u64, Failure> {
        offset
            .checked_sub(self.passed_on)
            .ok_or_else(|| failure("a large file can only be written in order"))
    }
}

/// A file too large to keep, which is open to be read.
struct Large<R> {
    size: u64,
    modified: Option<u64>,
    parts: R,
    /// What came last, from byte `start` of the file on.
    data: Vec<u8>,
    start: u64,
    /// Why no more of it comes. Every read then fails, so that no client takes
    /// what came for all of it.
    failed: Option<String>,
}

impl<R: Reading> Large<R> {
    /// Get the next part: false at the end.
    async fn more(&mut self) -> Result<bool, Failure> {
        let part = self.parts.next().await;
        let came = self.start + self.data.len() as u64;
        let result = match part {
            Ok(Some(part)) if came + part.len() as u64 <= self.size => {
                self.data.extend(part);
                return Ok(true);
            }
            Ok(None) if came == self.size => return Ok(false),
            // Another version of it than the one that was listed.
            Ok(_) => "the file changed: try again".to_string(),
            Err(e) => e,
        };
        self.failed = Some(result.clone());
        Err(failure(result))
    }

    /// The `length` bytes from `offset` on, or fewer at the end.
    async fn read(&mut self, offset: u64, length: usize) -> Result<&[u8], Failure> {
        if let Some(why) = &self.failed {
            return Err(failure(why.clone()));
        }
        if offset < self.start {
            return Err(failure("a large file can only be read in order"));
        }
        if offset >= self.size {
            // Once all of it came, this checks that nothing follows.
            if self.start + self.data.len() as u64 == self.size {
                self.more().await?;
            }
            return Ok(&[]);
        }
        loop {
            let passed = (offset - self.start).min(self.data.len() as u64);
            self.start += passed;
            self.data.drain(..passed as usize);
            if self.start == offset && self.data.len() >= length {
                break;
            }
            if !self.more().await? {
                break;
            }
        }
        Ok(&self.data[..self.data.len().min(length)])
    }
}

/// A client's SFTP session.
pub struct Sftp<F: Files> {
    files: F,
    /// What came, of which `answered` bytes are done with.
    input: Vec<u8>,
    answered: usize,
    handles: Vec<Option<Handle<F>>>,
    /// The bytes of open files, of all sessions.
    held: Rc<Cell<usize>>,
}

impl<F: Files> Drop for Sftp<F> {
    fn drop(&mut self) {
        for handle in self.handles.drain(..).flatten() {
            if let Handle::File(file) = handle {
                self.held.set(self.held.get() - file.data.len());
            }
        }
    }
}

impl<F: Files> Sftp<F> {
    pub fn new(files: F, held: Rc<Cell<usize>>) -> Sftp<F> {
        Sftp {
            files,
            input: Vec::new(),
            answered: 0,
            handles: Vec::new(),
            held,
        }
    }

    /// Take the `bytes` that came, for [`Sftp::answer`].
    pub fn input(&mut self, bytes: &[u8]) {
        self.input.drain(..self.answered);
        self.answered = 0;
        self.input.extend(bytes);
    }

    /// Do what the next message asks: what to answer, or None if it has not
    /// all come yet. One at a time, since a short message can have a long
    /// answer. After an error the session is over.
    pub async fn answer(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Some((length, rest)) = self.input[self.answered..].split_first_chunk() else {
            return Ok(None);
        };
        let length = u32::from_be_bytes(*length) as usize;
        if length == 0 || length > MAX_MESSAGE {
            return Err(format!("a message of {length} bytes"));
        }
        let Some(message) = rest.get(..length) else {
            return Ok(None);
        };
        let message = message.to_vec();
        self.answered += 4 + length;
        let answer = self.message(message[0], Reader(&message[1..])).await?.0;
        Ok(Some(
            [&(answer.len() as u32).to_be_bytes(), answer.as_slice()].concat(),
        ))
    }

    async fn message(&mut self, kind: u8, mut message: Reader<'_>) -> Result<Writer, String> {
        const INIT: u8 = 1;
        const VERSION: u8 = 2;
        if kind == INIT {
            return Ok(Writer(vec![VERSION]).u32(3));
        }
        let id = message.u32().map_err(|(_, e)| e)?;
        Ok(match self.request(kind, id, message).await {
            Ok(answer) => answer,
            Err((code, why)) => status(id, code, &why),
        })
    }

    async fn request(&mut self, kind: u8, id: u32, mut message: Reader<'_>) -> Result<Writer, Failure> {
        const OPEN: u8 = 3;
        const CLOSE: u8 = 4;
        const READ: u8 = 5;
        const WRITE: u8 = 6;
        const LSTAT: u8 = 7;
        const FSTAT: u8 = 8;
        const SETSTAT: u8 = 9;
        const FSETSTAT: u8 = 10;
        const OPENDIR: u8 = 11;
        const READDIR: u8 = 12;
        const REMOVE: u8 = 13;
        const MKDIR: u8 = 14;
        const RMDIR: u8 = 15;
        const REALPATH: u8 = 16;
        const STAT: u8 = 17;
        const RENAME: u8 = 18;
        let done = || Ok(status(id, STATUS_OK, ""));
        if matches!(kind, OPEN | OPENDIR) && self.handles.iter().flatten().count() >= MAX_OPEN {
            return Err(failure("too many open files"));
        }
        match kind {
            OPEN => {
                let (path, is_folder) = message.path_and_kind()?;
                let flags = message.u32()?;
                if is_folder && self.entry(&path)?.size.is_some() {
                    return Err(failure("this is a file"));
                }
                let handle = self.open(path, flags).await?;
                Ok(self.add(id, handle))
            }
            CLOSE => {
                let number = self.number(&mut message)?;
                self.close(number).await?;
                done()
            }
            READ => {
                let number = self.number(&mut message)?;
                let (offset, length) = (message.u64()?, message.u32()? as usize);
                let length = length.min(MAX_READ);
                let part = match &mut self.handles[number] {
                    Some(Handle::File(file)) => {
                        let start = usize::try_from(file.place(offset)?).unwrap_or(usize::MAX);
                        let part = &file.data[start.min(file.data.len())..];
                        &part[..part.len().min(length)]
                    }
                    Some(Handle::Large(file)) => file.read(offset, length).await?,
                    _ => return Err(failure("this is a folder")),
                };
                if part.is_empty() {
                    return Err((STATUS_END, "End of file".into()));
                }
                Ok(reply(DATA, id).string(part))
            }
            WRITE => {
                let number = self.number(&mut message)?;
                let offset = message.u64()?;
                self.write(number, offset, message.string()?).await?;
                done()
            }
            STAT | LSTAT => {
                let entry = self.entry(&message.path()?)?;
                Ok(reply(ATTRIBUTES, id).attributes(entry.size, entry.modified))
            }
            FSTAT => {
                let number = self.number(&mut message)?;
                let (size, modified) = match &self.handles[number] {
                    Some(Handle::File(file)) => (Some(file.size()), file.modified()),
                    Some(Handle::Large(file)) => (Some(file.size), file.modified),
                    Some(Handle::Folder { modified, .. }) => (None, *modified),
                    None => (None, None),
                };
                Ok(reply(ATTRIBUTES, id).attributes(size, modified))
            }
            // Squire's files have no owners, permissions or times to set.
            SETSTAT => match message.path().and_then(|path| self.entry(&path))? {
                _ if message.size()?.is_some() => Err(failure("open the file to change its size")),
                _ => done(),
            },
            FSETSTAT => {
                let number = self.number(&mut message)?;
                if let Some(size) = message.size()? {
                    let file = self.file_to_write(number)?;
                    if file.has_old_rest() && size > file.end() {
                        return Err(no_part());
                    }
                    file.old_size = 0;
                    self.resize(number, size)?;
                }
                done()
            }
            OPENDIR => {
                let path = message.path()?;
                let folder = Handle::Folder {
                    modified: self.entry(&path)?.modified,
                    entries: self.entries(&path)?,
                    given: 0,
                };
                Ok(self.add(id, folder))
            }
            READDIR => {
                let number = self.number(&mut message)?;
                let Some(Handle::Folder { entries, given, .. }) = &mut self.handles[number] else {
                    return Err(failure("this is a file"));
                };
                let next = &entries[*given..entries.len().min(*given + MAX_ENTRIES)];
                if next.is_empty() {
                    return Err((STATUS_END, "End of folder".into()));
                }
                *given += next.len();
                let now = self.files.now();
                let answer = reply(NAME, id).u32(next.len() as u32);
                Ok(next.iter().fold(answer, |answer, entry| {
                    answer
                        .string(entry.name.as_bytes())
                        .string(long_name(entry, now).as_bytes())
                        .attributes(entry.size, entry.modified)
                }))
            }
            REMOVE | RMDIR => {
                let path = message.path()?;
                match (self.entry(&path)?.size, kind) {
                    (None, REMOVE) => return Err(failure("this is a folder")),
                    (Some(_), RMDIR) => return Err(failure("this is a file")),
                    _ => {}
                }
                in_zone(&path)?;
                if self.stored(&path).is_ok() {
                    self.files.remove(&path).map_err(failure)?;
                }
                self.move_handles(&path, None);
                done()
            }
            MKDIR => {
                let path = message.path()?;
                in_zone(&path)?;
                self.files.make_folder(&path).map_err(failure)?;
                done()
            }
            REALPATH => {
                let path = format!("/{}", message.path()?.join("/"));
                let answer = reply(NAME, id).u32(1).string(path.as_bytes());
                Ok(answer.string(path.as_bytes()).u32(0))
            }
            RENAME => {
                let from = message.path()?;
                let (to, is_folder) = message.path_and_kind()?;
                in_zone(&from)?;
                in_zone(&to)?;
                self.rename(&from, &to, is_folder)?;
                done()
            }
            _ => Err((STATUS_UNSUPPORTED, "Squire has no such thing".into())),
        }
    }

    /// Hold `handle`, and answer with its number.
    fn add(&mut self, id: u32, handle: Handle<F>) -> Writer {
        let number = match self.handles.iter().position(Option::is_none) {
            Some(number) => number,
            None => {
                self.handles.push(None);
                self.handles.len() - 1
            }
        };
        self.handles[number] = Some(handle);
        reply(HANDLE, id).string(&(number as u32).to_be_bytes())
    }

    /// The number of an open handle.
    fn number(&self, message: &mut Reader) -> Result<usize, Failure> {
        let number = message.string()?.try_into().map(u32::from_be_bytes);
        number
            .ok()
            .map(|number| number as usize)
            .filter(|&number| self.handles.get(number).is_some_and(Option::is_some))
            .ok_or_else(|| failure("no such handle"))
    }

    async fn open(&mut self, path: Vec<String>, flags: u32) -> Result<Handle<F>, Failure> {
        let writes = flags & OPEN_WRITE != 0;
        let entry = match self.entry(&path) {
            Ok(entry) => Some(entry),
            Err((STATUS_NO_FILE, _)) if writes && flags & OPEN_CREATE != 0 => None,
            Err(e) => return Err(e),
        };
        let modified = entry.as_ref().and_then(|entry| entry.modified);
        let size = match entry {
            Some(Entry { size: None, .. }) => return Err(failure("this is a folder")),
            Some(_) if flags & OPEN_EXCLUSIVE != 0 => return Err(failure("the file is there already")),
            Some(Entry { size, .. }) => size,
            None => {
                // Now, rather than when all of it came.
                if self.entry(&path[..path.len() - 1])?.size.is_some() {
                    return Err(no_file());
                }
                in_zone(&path)?;
                None
            }
        };
        let is_new = size.is_none() || (writes && flags & OPEN_TRUNCATE != 0);
        let mut data = Vec::new();
        let mut old_size = 0;
        if !is_new {
            data = match (self.unsaved(&path), size.unwrap_or(0)) {
                (Some(file), _) if file.passed_on > 0 || file.has_old_rest() => {
                    return Err(failure("it is still being copied"));
                }
                (Some(file), size) => {
                    self.check_room(size)?;
                    file.data.clone()
                }
                (None, size) if size > MAX_KEPT => {
                    // `scp` replaces a file without saying so here.
                    if writes && flags & (OPEN_READ | OPEN_APPEND) != 0 {
                        return Err(no_part());
                    }
                    if !writes {
                        return Ok(Handle::Large(Large {
                            size,
                            modified,
                            parts: self.files.read(&path).await.map_err(failure)?,
                            data: Vec::new(),
                            start: 0,
                            failed: None,
                        }));
                    }
                    old_size = size;
                    Vec::new()
                }
                (None, size) => {
                    // Before the store sends it.
                    self.check_room(size)?;
                    let _reserved = Held::new(&self.held, size as usize);
                    self.read(&path, size).await?
                }
            };
        }
        self.held.set(self.held.get() + data.len());
        Ok(Handle::File(File {
            path: Some(path),
            data,
            passed_on: 0,
            saving: None,
            writes,
            appends: flags & OPEN_APPEND != 0,
            old_size,
            modified,
            is_changed: is_new,
            is_broken: false,
        }))
    }

    /// All of the file at `path`, which has `size` bytes.
    async fn read(&self, path: &[String], size: u64) -> Result<Vec<u8>, Failure> {
        let mut parts = self.files.read(path).await.map_err(failure)?;
        let mut data = Vec::new();
        while let Some(part) = parts.next().await.map_err(failure)? {
            data.extend(part);
            if data.len() as u64 > size {
                return Err(failure("the file changed: try again"));
            }
        }
        Ok(data)
    }

    fn check_room(&self, more: u64) -> Result<(), Failure> {
        check_room(&self.held, more)
    }

    async fn write(&mut self, number: usize, offset: u64, bytes: &[u8]) -> Result<(), Failure> {
        let file = self.file_to_write(number)?;
        let offset = if file.appends { file.size() } else { offset };
        let end = offset.saturating_add(bytes.len() as u64);
        let result = self.make_place(number, offset, end).await;
        let file = self.file_to_write(number)?;
        match &result {
            Ok(place) => file.data[*place..*place + bytes.len()].copy_from_slice(bytes),
            Err(_) => file.is_broken = true,
        }
        result.map(|_| ())
    }

    /// Make room in a file for bytes from `offset` to `end`: where they go in
    /// its `data`.
    async fn make_place(&mut self, number: usize, offset: u64, end: u64) -> Result<usize, Failure> {
        let file = self.file_to_write(number)?;
        file.place(offset)?;
        if file.has_old_rest() && offset > file.end() {
            return Err(no_part());
        }
        if end - file.passed_on > MAX_KEPT {
            // Half of what is there, so that parts can still come somewhat
            // out of order.
            let count = (offset - file.passed_on)
                .min(MAX_KEPT / 2)
                .min(file.data.len() as u64) as usize;
            self.pass_on(number, count).await?;
        }
        let old_end = self.file_to_write(number)?.end();
        self.resize(number, end.max(old_end))?;
        Ok(self.file_to_write(number)?.place(offset)? as usize)
    }

    /// Pass the first `count` bytes that a file still has on to the store.
    async fn pass_on(&mut self, number: usize, count: usize) -> Result<(), Failure> {
        let Some(Handle::File(file)) = &mut self.handles[number] else {
            return Err(failure("this is no file to write"));
        };
        if file.is_broken {
            return Err(failure("some of it is missing"));
        }
        let part = file.data.drain(..count).collect();
        self.held.set(self.held.get() - count);
        let _sent = Held::new(&self.held, count);
        file.passed_on += count as u64;
        // One that was removed goes nowhere.
        let Some(path) = &file.path else { return Ok(()) };
        if file.saving.is_none() {
            file.saving = Some(self.files.save(path).map_err(failure)?);
        }
        match &mut file.saving {
            Some(saving) => saving.add(part).await.map_err(failure),
            None => Ok(()),
        }
    }

    fn file_to_write(&mut self, number: usize) -> Result<&mut File<F::Saving>, Failure> {
        match &mut self.handles[number] {
            Some(Handle::File(file)) if file.writes => Ok(file),
            _ => Err(failure("it was not opened to be written")),
        }
    }

    /// End what is known of a file at `size`: new bytes are zero.
    fn resize(&mut self, number: usize, size: u64) -> Result<(), Failure> {
        let held = self.held.clone();
        let file = self.file_to_write(number)?;
        let old = file.data.len();
        file.is_changed = true;
        let result = file.place(size).and_then(|kept| match kept > MAX_KEPT {
            true => Err(no_part()),
            false => check_room(&held, kept.saturating_sub(old as u64)).map(|()| kept),
        });
        match result {
            Ok(kept) => file.data.resize(kept as usize, 0),
            Err(_) => file.is_broken = true,
        }
        held.set(held.get() - old + file.data.len());
        result.map(|_| ())
    }

    /// Save a file, if it changed.
    async fn close(&mut self, number: usize) -> Result<(), Failure> {
        let Some(Handle::File(file)) = self.handles[number].take() else {
            return Ok(());
        };
        self.held.set(self.held.get() - file.data.len());
        let _sent = Held::new(&self.held, file.data.len());
        match file.path {
            Some(_) if file.is_broken => Err(failure("not saved: some of it is missing")),
            Some(_) if file.is_changed && file.has_old_rest() => Err(no_part()),
            Some(path) if file.is_changed => {
                let mut saving = match file.saving {
                    Some(saving) => saving,
                    None => self.files.save(&path).map_err(failure)?,
                };
                saving.add(file.data).await.map_err(failure)?;
                saving.finish().await.map_err(failure)
            }
            _ => Ok(()),
        }
    }

    /// Move `from` to `to`, which has to be a folder if it `is_folder`.
    fn rename(&mut self, from: &[String], to: &[String], is_folder: bool) -> Result<(), Failure> {
        if is_folder && self.entry(from)?.size.is_some() {
            return Err(no_file());
        }
        if self.unsaved(to).is_some() {
            return Err(failure("the file is there already"));
        }
        // The store has been told where to save it.
        let is_passed_on = |handle: &Handle<F>| match handle {
            Handle::File(file) => {
                file.saving.is_some() && file.path.as_ref().is_some_and(|path| path.starts_with(from))
            }
            _ => false,
        };
        if self.handles.iter().flatten().any(is_passed_on) {
            return Err(failure("it is still being copied"));
        }
        match self.stored(from) {
            Ok(_) => self.files.rename(from, to).map_err(failure)?,
            // One that is not saved yet only has to be saved elsewhere.
            Err(e) if self.unsaved(from).is_none() => return Err(e),
            Err(_) => {
                if self.stored(to).is_ok() {
                    return Err(failure("the file is there already"));
                }
                if self.entry(&to[..to.len() - 1])?.size.is_some() {
                    return Err(no_file());
                }
            }
        }
        self.move_handles(from, Some(to));
        Ok(())
    }

    /// Save the open files at `from`, or in it, at `to` instead, or not at
    /// all.
    fn move_handles(&mut self, from: &[String], to: Option<&[String]>) {
        for handle in self.handles.iter_mut().flatten() {
            if let Handle::File(file) = handle
                && let Some(rest) = file.path.as_ref().and_then(|path| path.strip_prefix(from))
            {
                file.path = to.map(|to| [to, rest].concat());
            }
        }
    }

    /// The file at `path`, if it is open and has changes to save.
    fn unsaved(&self, path: &[String]) -> Option<&File<F::Saving>> {
        self.handles.iter().flatten().find_map(|handle| match handle {
            Handle::File(file) if file.is_changed && file.path.as_deref() == Some(path) => Some(file),
            _ => None,
        })
    }

    fn entries(&self, path: &[String]) -> Result<Vec<Entry>, Failure> {
        if path.is_empty() {
            return Ok(ZONES.map(Entry::top).into());
        }
        match self.entry(path)?.size {
            None => self.files.entries(path).map_err(failure),
            Some(_) => Err(failure("this is a file")),
        }
    }

    /// What is at `path`, as the client sees it: with what it did not save
    /// yet.
    fn entry(&self, path: &[String]) -> Result<Entry, Failure> {
        match (self.unsaved(path), path.last()) {
            (Some(file), Some(name)) => Ok(Entry {
                name: name.clone(),
                size: Some(file.size()),
                modified: file.modified(),
            }),
            _ => self.stored(path),
        }
    }

    /// What the store has at `path`.
    fn stored(&self, path: &[String]) -> Result<Entry, Failure> {
        let Some((name, folder)) = path.split_last() else {
            return Ok(Entry::top("/"));
        };
        if folder.is_empty() {
            return match ZONES.contains(&name.as_str()) {
                true => Ok(Entry::top(name)),
                false => Err(no_file()),
            };
        }
        // The parents first: the store's errors do not say what is missing.
        if self.stored(folder)?.size.is_some() {
            return Err(no_file());
        }
        let entries = self.files.entries(folder).map_err(failure)?;
        entries.into_iter().find(|e| e.name == *name).ok_or_else(no_file)
    }
}

/// Bytes that are held while the store sends or takes them.
struct Held {
    all: Rc<Cell<usize>>,
    count: usize,
}

impl Held {
    fn new(all: &Rc<Cell<usize>>, count: usize) -> Held {
        all.set(all.get() + count);
        Held {
            all: all.clone(),
            count,
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.all.set(self.all.get() - self.count);
    }
}

/// Fail unless `more` bytes of files can be held besides the `held` ones.
fn check_room(held: &Cell<usize>, more: u64) -> Result<(), Failure> {
    match more <= MAX_HELD.saturating_sub(held.get()) as u64 {
        true => Ok(()),
        false => Err(failure("too many files are being copied: try again later")),
    }
}

/// Fail unless `path` is inside a zone, and so not one itself.
fn in_zone(path: &[String]) -> Result<(), Failure> {
    match path {
        [zone, _, ..] if ZONES.contains(&zone.as_str()) => Ok(()),
        _ => Err(failure("only what is in /user and /system can change")),
    }
}

/// The names in `path`, from the top.
fn resolve(path: &str) -> Vec<String> {
    let mut names = match path.starts_with('/') {
        true => Vec::new(),
        false => vec!["user".to_string()],
    };
    for name in path.split('/') {
        match name {
            "" | "." => {}
            ".." => drop(names.pop()),
            name => names.push(name.into()),
        }
    }
    names
}

/// An entry's line for people, as `ls -l` shows it at the time `now`.
fn long_name(entry: &Entry, now: u64) -> String {
    let kind = if entry.size.is_some() {
        "-rw-------"
    } else {
        "drwx------"
    };
    let size = entry.size.unwrap_or(0);
    let date = entry
        .modified
        .map(|modified| date(modified, now))
        .unwrap_or_default();
    format!("{kind} 1 squire squire {size:>10} {date:12} {}", entry.name)
}

/// The date `seconds` after the start of 1970, in UTC, as `ls -l` shows it at
/// the time `now`: with the time of day (`Dec 23 09:46`), or with the year
/// (`Dec 23  2025`) if it is over half a year ago or still to come.
fn date(seconds: u64, now: u64) -> String {
    const DAY: u64 = 24 * 60 * 60;
    const HALF_YEAR: u64 = 365 * DAY / 2;
    // The calendar repeats every 400 years.
    const CYCLE: u64 = 400 * 365 + 97;
    let is_recent = now.checked_sub(seconds).is_some_and(|age| age < HALF_YEAR);
    let mut left = seconds / DAY;
    let mut year = 1970 + left / CYCLE * 400;
    left %= CYCLE;
    let is_leap =
        |year: u64| year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    while left >= 365 + u64::from(is_leap(year)) {
        left -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let months = [
        ("Jan", 31),
        ("Feb", 28 + u64::from(is_leap(year))),
        ("Mar", 31),
        ("Apr", 30),
        ("May", 31),
        ("Jun", 30),
        ("Jul", 31),
        ("Aug", 31),
        ("Sep", 30),
        ("Oct", 31),
        ("Nov", 30),
        ("Dec", 31),
    ];
    let mut name = "";
    for (month, days) in months {
        name = month;
        if left < days {
            break;
        }
        left -= days;
    }
    let day = left + 1;
    let minutes = seconds % DAY / 60;
    match is_recent {
        true => format!("{name} {day:>2} {:02}:{:02}", minutes / 60, minutes % 60),
        false => format!("{name} {day:>2}  {year}"),
    }
}

/// A message's fields, in order.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], Failure> {
        let (taken, rest) = self
            .0
            .split_at_checked(count)
            .ok_or((STATUS_BAD_MESSAGE, "the message is too short".to_string()))?;
        self.0 = rest;
        Ok(taken)
    }

    fn u32(&mut self) -> Result<u32, Failure> {
        let bytes = self.take(4)?.try_into().expect("4 bytes");
        Ok(u32::from_be_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, Failure> {
        let bytes = self.take(8)?.try_into().expect("8 bytes");
        Ok(u64::from_be_bytes(bytes))
    }

    fn string(&mut self) -> Result<&'a [u8], Failure> {
        let length = self.u32()? as usize;
        self.take(length)
    }

    fn path(&mut self) -> Result<Vec<String>, Failure> {
        Ok(self.path_and_kind()?.0)
    }

    /// A path, and whether it can only be a folder's, as `apps/` is.
    fn path_and_kind(&mut self) -> Result<(Vec<String>, bool), Failure> {
        let path = std::str::from_utf8(self.string()?).map_err(|_| failure("the path is not UTF-8"))?;
        let is_folder = matches!(path.rsplit('/').next(), Some("" | "." | ".."));
        Ok((resolve(path), is_folder))
    }

    /// The size among a file's attributes, if there is one: it is the first.
    fn size(&mut self) -> Result<Option<u64>, Failure> {
        match self.u32()? & ATTRIBUTE_SIZE {
            0 => Ok(None),
            _ => self.u64().map(Some),
        }
    }
}

const STATUS: u8 = 101;
const HANDLE: u8 = 102;
const DATA: u8 = 103;
const NAME: u8 = 104;
const ATTRIBUTES: u8 = 105;

/// The start of the answer to the request `id`.
fn reply(kind: u8, id: u32) -> Writer {
    Writer(vec![kind]).u32(id)
}

fn status(id: u32, code: u32, message: &str) -> Writer {
    let answer = reply(STATUS, id).u32(code);
    answer.string(message.as_bytes()).string(b"en")
}

/// A message, built a field at a time.
struct Writer(Vec<u8>);

impl Writer {
    fn u32(mut self, value: u32) -> Writer {
        self.0.extend(value.to_be_bytes());
        self
    }

    fn string(self, bytes: &[u8]) -> Writer {
        let mut message = self.u32(bytes.len() as u32);
        message.0.extend(bytes);
        message
    }

    /// Those of a file of `size` bytes, or of a folder, that last changed at
    /// `modified`. Dates past 2106 do not fit, and are left out.
    fn attributes(self, size: Option<u64>, modified: Option<u64>) -> Writer {
        let modified = modified.and_then(|seconds| u32::try_from(seconds).ok());
        let times = modified.map_or(0, |_| ATTRIBUTE_TIMES);
        let message = match size {
            Some(size) => {
                let mut message = self.u32(ATTRIBUTE_SIZE | ATTRIBUTE_PERMISSIONS | times);
                message.0.extend(size.to_be_bytes());
                message.u32(0o100600)
            }
            None => self.u32(ATTRIBUTE_PERMISSIONS | times).u32(0o040700),
        };
        match modified {
            // When it was last read, which the store does not keep, comes
            // first.
            Some(seconds) => message.u32(seconds).u32(seconds),
            None => message,
        }
    }
}

#[cfg(test)]
mod tests;
