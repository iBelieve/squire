//! Copying files: the SFTP protocol, version 3, which `scp` and `sftp` speak
//! (draft-ietf-secsh-filexfer-02).
//!
//! It serves the store's zones: `/user` and `/system`, as the shell's `zone`
//! does. A path that does not start with `/` is in `/user`. The apps' zones
//! are not there, since asking for one makes it.
//!
//! The store saves a file whole, as a new version. So what a client writes is
//! kept here until it closes the file: if the connection ends before, the
//! file stays as it was.

use std::cell::Cell;
use std::rc::Rc;

/// The longest message to take. Clients send 32 KiB of a file at a time.
const MAX_MESSAGE: usize = 256 * 1024;

/// The most bytes of a file to answer with at a time.
const MAX_READ: usize = 32 * 1024;

/// The most files and folders a client can have open.
const MAX_OPEN: usize = 16;

/// The most bytes a file can have: the store takes no more.
const MAX_FILE: u64 = 1024 * 1024;

/// The most bytes of open files, of all clients together.
pub const MAX_HELD: usize = 16 * 1024 * 1024;

/// The entries of a folder to answer with at a time.
const MAX_ENTRIES: usize = 100;

/// Where files are: the store, or a stand-in for tests. A path is the names
/// in it, the zone's first, and is never empty.
pub trait Files {
    fn entries(&self, path: &[String]) -> Result<Vec<Entry>, String>;
    fn read(&self, path: &[String]) -> Result<Vec<u8>, String>;
    fn write(&self, path: &[String], data: &[u8]) -> Result<(), String>;
    fn make_folder(&self, path: &[String]) -> Result<(), String>;
    fn remove(&self, path: &[String]) -> Result<(), String>;
    fn rename(&self, from: &[String], to: &[String]) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    /// A file's size, or None for a folder.
    pub size: Option<u64>,
}

const ZONES: [&str; 2] = ["system", "user"];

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

/// What went wrong with a request: a status, and a message for people.
type Failure = (u32, String);

fn failure(message: impl Into<String>) -> Failure {
    (STATUS_FAILURE, message.into())
}

fn no_file() -> Failure {
    (STATUS_NO_FILE, "No such file or folder".into())
}

enum Handle {
    File {
        /// Where to save it: it moves with the file, and is None once that
        /// is removed.
        path: Option<Vec<String>>,
        data: Vec<u8>,
        writes: bool,
        /// Whether all that is written goes to its end.
        appends: bool,
        /// Whether `data` has to be saved.
        is_changed: bool,
        /// Whether there was no room for some of what was written: then the
        /// file stays as it was.
        is_broken: bool,
    },
    Folder {
        entries: Vec<Entry>,
        /// How many were answered with.
        given: usize,
    },
}

/// A client's SFTP session.
pub struct Sftp<F> {
    files: F,
    /// What came, of which `answered` bytes are done with.
    input: Vec<u8>,
    answered: usize,
    handles: Vec<Option<Handle>>,
    /// The bytes of open files, of all sessions.
    held: Rc<Cell<usize>>,
}

impl<F> Drop for Sftp<F> {
    fn drop(&mut self) {
        for handle in self.handles.drain(..).flatten() {
            if let Handle::File { data, .. } = handle {
                self.held.set(self.held.get() - data.len());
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
    pub fn answer(&mut self) -> Result<Option<Vec<u8>>, String> {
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
        let answer = self.message(message[0], Reader(&message[1..]))?.0;
        Ok(Some(
            [&(answer.len() as u32).to_be_bytes(), answer.as_slice()].concat(),
        ))
    }

    fn message(&mut self, kind: u8, mut message: Reader) -> Result<Writer, String> {
        const INIT: u8 = 1;
        const VERSION: u8 = 2;
        if kind == INIT {
            return Ok(Writer(vec![VERSION]).u32(3));
        }
        let id = message.u32().map_err(|(_, e)| e)?;
        Ok(match self.request(kind, id, message) {
            Ok(answer) => answer,
            Err((code, why)) => status(id, code, &why),
        })
    }

    fn request(&mut self, kind: u8, id: u32, mut message: Reader) -> Result<Writer, Failure> {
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
                let handle = self.open(path, flags)?;
                Ok(self.add(id, handle))
            }
            CLOSE => {
                let number = self.number(&mut message)?;
                self.close(number)?;
                done()
            }
            READ => {
                let number = self.number(&mut message)?;
                let (offset, length) = (message.u64()?, message.u32()? as usize);
                let Some(Handle::File { data, .. }) = &self.handles[number] else {
                    return Err(failure("this is a folder"));
                };
                let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
                let part = &data[start..];
                if part.is_empty() {
                    return Err((STATUS_END, "End of file".into()));
                }
                Ok(reply(DATA, id).string(&part[..part.len().min(length).min(MAX_READ)]))
            }
            WRITE => {
                let number = self.number(&mut message)?;
                let offset = message.u64()?;
                self.write(number, offset, message.string()?)?;
                done()
            }
            STAT | LSTAT => {
                let entry = self.entry(&message.path()?)?;
                Ok(reply(ATTRIBUTES, id).attributes(entry.size))
            }
            FSTAT => {
                let number = self.number(&mut message)?;
                let size = match &self.handles[number] {
                    Some(Handle::File { data, .. }) => Some(data.len() as u64),
                    _ => None,
                };
                Ok(reply(ATTRIBUTES, id).attributes(size))
            }
            // Squire's files have no owners, permissions or times to set.
            SETSTAT => match message.path().and_then(|path| self.entry(&path))? {
                _ if message.size()?.is_some() => Err(failure("open the file to change its size")),
                _ => done(),
            },
            FSETSTAT => {
                let number = self.number(&mut message)?;
                if let Some(size) = message.size()? {
                    self.resize(number, size)?;
                }
                done()
            }
            OPENDIR => {
                let path = message.path()?;
                let entries = self.entries(&path)?;
                Ok(self.add(id, Handle::Folder { entries, given: 0 }))
            }
            READDIR => {
                let number = self.number(&mut message)?;
                let Some(Handle::Folder { entries, given }) = &mut self.handles[number] else {
                    return Err(failure("this is a file"));
                };
                let next = &entries[*given..entries.len().min(*given + MAX_ENTRIES)];
                if next.is_empty() {
                    return Err((STATUS_END, "End of folder".into()));
                }
                *given += next.len();
                let answer = reply(NAME, id).u32(next.len() as u32);
                Ok(next.iter().fold(answer, |answer, entry| {
                    answer
                        .string(entry.name.as_bytes())
                        .string(long_name(entry).as_bytes())
                        .attributes(entry.size)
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
    fn add(&mut self, id: u32, handle: Handle) -> Writer {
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

    fn open(&mut self, path: Vec<String>, flags: u32) -> Result<Handle, Failure> {
        let writes = flags & OPEN_WRITE != 0;
        let entry = match self.entry(&path) {
            Ok(entry) => Some(entry),
            Err((STATUS_NO_FILE, _)) if writes && flags & OPEN_CREATE != 0 => None,
            Err(e) => return Err(e),
        };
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
        if !is_new {
            // Before the store sends it.
            self.check_room(size.unwrap_or(0))?;
            data = match self.unsaved(&path) {
                Some(data) => data.clone(),
                None => self.files.read(&path).map_err(failure)?,
            };
        }
        self.held.set(self.held.get() + data.len());
        Ok(Handle::File {
            path: Some(path),
            data,
            writes,
            appends: flags & OPEN_APPEND != 0,
            is_changed: is_new,
            is_broken: false,
        })
    }

    /// Fail unless `more` bytes of files can be held.
    fn check_room(&self, more: u64) -> Result<(), Failure> {
        // A file that is read can have grown since its size was checked.
        let room = MAX_HELD.saturating_sub(self.held.get()) as u64;
        match more <= room {
            true => Ok(()),
            false => Err(failure(format!(
                "too big: open files can have {} MiB in all",
                MAX_HELD >> 20
            ))),
        }
    }

    fn write(&mut self, number: usize, offset: u64, bytes: &[u8]) -> Result<(), Failure> {
        let (old, appends) = match &self.handles[number] {
            Some(Handle::File { data, appends, .. }) => (data.len() as u64, *appends),
            _ => (0, false),
        };
        let offset = if appends { old } else { offset };
        let end = offset.saturating_add(bytes.len() as u64);
        self.resize(number, end.max(old))?;
        if let Some(Handle::File { data, .. }) = &mut self.handles[number] {
            // It has room: `resize` made it.
            data[offset as usize..end as usize].copy_from_slice(bytes);
        }
        Ok(())
    }

    /// Give a file `size` bytes: new ones are zero.
    fn resize(&mut self, number: usize, size: u64) -> Result<(), Failure> {
        let old = match &self.handles[number] {
            Some(Handle::File {
                data, writes: true, ..
            }) => data.len(),
            _ => return Err(failure("it was not opened to be written")),
        };
        let room = match size > MAX_FILE {
            true => Err(failure("too big: a file can have at most 1 MiB")),
            false => self.check_room(size.saturating_sub(old as u64)),
        };
        if let Some(Handle::File {
            data,
            is_changed,
            is_broken,
            ..
        }) = &mut self.handles[number]
        {
            match room {
                Ok(()) => data.resize(size as usize, 0),
                Err(_) => *is_broken = true,
            }
            *is_changed = true;
            self.held.set(self.held.get() - old + data.len());
        }
        room
    }

    /// Save a file, if it changed.
    fn close(&mut self, number: usize) -> Result<(), Failure> {
        let Some(Handle::File {
            path,
            data,
            is_changed,
            is_broken,
            ..
        }) = self.handles[number].take()
        else {
            return Ok(());
        };
        self.held.set(self.held.get() - data.len());
        match path {
            Some(_) if is_broken => Err(failure("not saved: some of it is missing")),
            Some(path) if is_changed => self.files.write(&path, &data).map_err(failure),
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
            if let Handle::File { path, .. } = handle
                && let Some(rest) = path.as_ref().and_then(|path| path.strip_prefix(from))
            {
                *path = to.map(|to| [to, rest].concat());
            }
        }
    }

    /// What the file at `path` has in it, if it is open and has changes to
    /// save.
    fn unsaved(&self, path: &[String]) -> Option<&Vec<u8>> {
        self.handles.iter().flatten().find_map(|handle| match handle {
            Handle::File {
                path: Some(place),
                data,
                is_changed: true,
                ..
            } if place == path => Some(data),
            _ => None,
        })
    }

    fn entries(&self, path: &[String]) -> Result<Vec<Entry>, Failure> {
        if path.is_empty() {
            let zones = ZONES.iter().map(|&zone| Entry {
                name: zone.into(),
                size: None,
            });
            return Ok(zones.collect());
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
            (Some(data), Some(name)) => Ok(Entry {
                name: name.clone(),
                size: Some(data.len() as u64),
            }),
            _ => self.stored(path),
        }
    }

    /// What the store has at `path`.
    fn stored(&self, path: &[String]) -> Result<Entry, Failure> {
        let Some((name, folder)) = path.split_last() else {
            return Ok(Entry {
                name: "/".into(),
                size: None,
            });
        };
        if folder.is_empty() {
            return match ZONES.contains(&name.as_str()) {
                true => Ok(Entry {
                    name: name.clone(),
                    size: None,
                }),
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

/// An entry's line for people, as `ls -l` shows it.
fn long_name(entry: &Entry) -> String {
    let kind = if entry.size.is_some() {
        "-rw-------"
    } else {
        "drwx------"
    };
    let size = entry.size.unwrap_or(0);
    format!("{kind} 1 squire squire {size:>10} {}", entry.name)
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

    /// Those of a file of `size` bytes, or of a folder.
    fn attributes(self, size: Option<u64>) -> Writer {
        match size {
            Some(size) => {
                let mut message = self.u32(ATTRIBUTE_SIZE | ATTRIBUTE_PERMISSIONS);
                message.0.extend(size.to_be_bytes());
                message.u32(0o100600)
            }
            None => self.u32(ATTRIBUTE_PERMISSIONS).u32(0o040700),
        }
    }
}

#[cfg(test)]
mod tests;
