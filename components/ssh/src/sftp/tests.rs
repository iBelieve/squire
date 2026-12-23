//! The protocol with files in memory. The QEMU test (tools/ssh-test.sh)
//! copies files with OpenSSH's `scp` and `sftp`.

use super::*;
use futures::executor::block_on;
use std::cell::RefCell;
use std::collections::BTreeMap;

/// Files by path, and folders as None.
#[derive(Clone, Default)]
struct Memory(Rc<RefCell<BTreeMap<String, Option<Vec<u8>>>>>);

/// What is left of a file that is read.
struct Parts(Vec<u8>);

impl Reading for Parts {
    async fn next(&mut self) -> Result<Option<Vec<u8>>, String> {
        let part: Vec<u8> = self.0.drain(..self.0.len().min(50_000)).collect();
        Ok((!part.is_empty()).then_some(part))
    }
}

struct Draft {
    files: Memory,
    path: String,
    data: Vec<u8>,
}

impl Saving for Draft {
    async fn add(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.data.extend(bytes);
        Ok(())
    }

    async fn finish(self) -> Result<(), String> {
        self.files.0.borrow_mut().insert(self.path, Some(self.data));
        Ok(())
    }
}

impl Files for Memory {
    type Reading = Parts;
    type Saving = Draft;

    fn entries(&self, path: &[String]) -> Result<Vec<Entry>, String> {
        let folder = path.join("/") + "/";
        let files = self.0.borrow();
        let inside = files.iter().filter_map(|(path, data)| {
            let name = path.strip_prefix(&folder)?;
            (!name.contains('/')).then(|| Entry {
                name: name.into(),
                size: data.as_ref().map(|d| d.len() as u64),
            })
        });
        Ok(inside.collect())
    }

    async fn read(&self, path: &[String]) -> Result<Parts, String> {
        let files = self.0.borrow();
        let data = files.get(&path.join("/")).cloned().flatten();
        Ok(Parts(data.ok_or("not a file")?))
    }

    fn save(&self, path: &[String]) -> Result<Draft, String> {
        Ok(Draft {
            files: self.clone(),
            path: path.join("/"),
            data: Vec::new(),
        })
    }

    fn make_folder(&self, path: &[String]) -> Result<(), String> {
        self.0.borrow_mut().insert(path.join("/"), None);
        Ok(())
    }

    fn remove(&self, path: &[String]) -> Result<(), String> {
        self.0.borrow_mut().remove(&path.join("/"));
        Ok(())
    }

    fn rename(&self, from: &[String], to: &[String]) -> Result<(), String> {
        let file = self.0.borrow_mut().remove(&from.join("/")).ok_or("not there")?;
        self.0.borrow_mut().insert(to.join("/"), file);
        Ok(())
    }
}

/// A session with the folder `user/apps` and the file `user/notes`.
fn session() -> (Sftp<Memory>, Memory) {
    let files = Memory::default();
    files.0.borrow_mut().insert("user/apps".into(), None);
    files
        .0
        .borrow_mut()
        .insert("user/notes".into(), Some(b"some notes".to_vec()));
    (Sftp::new(files.clone(), Rc::default()), files)
}

/// The answer to the message `kind` with the fields that `fields` adds.
fn ask(sftp: &mut Sftp<Memory>, kind: u8, fields: impl FnOnce(Writer) -> Writer) -> Writer {
    let message = fields(reply(kind, 7)).0;
    sftp.input(&(message.len() as u32).to_be_bytes());
    sftp.input(&message);
    let answer = block_on(sftp.answer()).unwrap().unwrap();
    assert_eq!(answer[..4], (answer.len() as u32 - 4).to_be_bytes());
    assert_eq!(answer[5..9], 7u32.to_be_bytes());
    assert_eq!(block_on(sftp.answer()), Ok(None));
    Writer(answer[4..].to_vec())
}

fn code(answer: Writer) -> u32 {
    assert_eq!(answer.0[0], STATUS);
    Reader(&answer.0[5..]).u32().unwrap()
}

fn open(sftp: &mut Sftp<Memory>, path: &str, flags: u32) -> Result<Vec<u8>, u32> {
    let answer = ask(sftp, 3, |m| m.string(path.as_bytes()).u32(flags).u32(0));
    match answer.0[0] {
        HANDLE => Ok(Reader(&answer.0[5..]).string().unwrap().to_vec()),
        _ => Err(code(answer)),
    }
}

fn u64_(mut message: Writer, value: u64) -> Writer {
    message.0.extend(value.to_be_bytes());
    message
}

fn write(sftp: &mut Sftp<Memory>, handle: &[u8], offset: u64, bytes: &[u8]) -> u32 {
    code(ask(sftp, 6, |m| u64_(m.string(handle), offset).string(bytes)))
}

fn close(sftp: &mut Sftp<Memory>, handle: &[u8]) -> u32 {
    code(ask(sftp, 4, |m| m.string(handle)))
}

fn rename(sftp: &mut Sftp<Memory>, from: &str, to: &str) -> u32 {
    let paths = |m: Writer| m.string(from.as_bytes()).string(to.as_bytes());
    code(ask(sftp, 18, paths))
}

const READ: u32 = OPEN_READ;
const UPLOAD: u32 = OPEN_WRITE | OPEN_CREATE | OPEN_TRUNCATE;

#[test]
fn it_says_which_version_it_speaks() {
    let (mut sftp, _) = session();
    // A byte at a time, as a network could.
    for byte in [0, 0, 0, 5, 1, 0, 0, 0] {
        sftp.input(&[byte]);
        assert_eq!(block_on(sftp.answer()), Ok(None));
    }
    sftp.input(&[3]);
    assert_eq!(block_on(sftp.answer()), Ok(Some(vec![0, 0, 0, 5, 2, 0, 0, 0, 3])));
}

#[test]
fn a_file_is_saved_when_it_is_closed() {
    let (mut sftp, files) = session();
    let handle = open(&mut sftp, "apps/new", UPLOAD).unwrap();
    // Parts can come in any order.
    assert_eq!(write(&mut sftp, &handle, 3, b"def"), STATUS_OK);
    assert_eq!(write(&mut sftp, &handle, 0, b"abc"), STATUS_OK);
    assert!(!files.0.borrow().contains_key("user/apps/new"));
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert_eq!(files.0.borrow()["user/apps/new"], Some(b"abcdef".to_vec()));
    assert_eq!(sftp.held.get(), 0);
    assert_eq!(close(&mut sftp, &handle), STATUS_FAILURE);
}

#[test]
fn a_copy_that_stops_leaves_the_file_alone() {
    let (mut sftp, files) = session();
    let held = sftp.held.clone();
    let handle = open(&mut sftp, "notes", UPLOAD).unwrap();
    write(&mut sftp, &handle, 0, b"half");
    assert_eq!(held.get(), 4);
    drop(sftp);
    assert_eq!(held.get(), 0);
    assert_eq!(files.0.borrow()["user/notes"], Some(b"some notes".to_vec()));
}

#[test]
fn a_file_is_read_in_parts() {
    let (mut sftp, _) = session();
    let handle = open(&mut sftp, "/user/./apps/../notes", READ).unwrap();
    let mut read = |offset| ask(&mut sftp, 5, |m| u64_(m.string(&handle), offset).u32(6));
    assert_eq!(read(0).0, reply(DATA, 7).string(b"some n").0);
    assert_eq!(read(6).0, reply(DATA, 7).string(b"otes").0);
    assert_eq!(code(read(10)), STATUS_END);
    assert_eq!(code(read(u64::MAX)), STATUS_END);
    assert_eq!(write(&mut sftp, &handle, 0, b"x"), STATUS_FAILURE);
}

/// Bytes that are not all alike.
fn bytes(count: usize) -> Vec<u8> {
    (0..count).map(|i| (i * 31 + i / 4096) as u8).collect()
}

#[test]
fn a_large_file_passes_through() {
    let (mut sftp, files) = session();
    let large = bytes(5 * MAX_KEPT as usize + 1);
    let handle = open(&mut sftp, "notes", UPLOAD).unwrap();
    let mut parts: Vec<_> = large.chunks(MAX_READ).enumerate().collect();
    // Two change places now and then.
    for pair in parts.chunks_mut(2).step_by(3) {
        pair.reverse();
    }
    for (i, part) in parts {
        assert_eq!(write(&mut sftp, &handle, (i * MAX_READ) as u64, part), STATUS_OK);
        assert!(sftp.held.get() <= MAX_KEPT as usize);
    }
    assert_eq!(files.0.borrow()["user/notes"], Some(b"some notes".to_vec()));
    // Until it is saved, it has a size, but cannot be read or moved.
    let answer = ask(&mut sftp, 17, |m| m.string(b"notes"));
    assert_eq!(
        answer.0,
        reply(ATTRIBUTES, 7).attributes(Some(large.len() as u64)).0
    );
    assert_eq!(open(&mut sftp, "notes", READ), Err(STATUS_FAILURE));
    assert_eq!(rename(&mut sftp, "notes", "moved"), STATUS_FAILURE);
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert!(files.0.borrow()["user/notes"].as_ref() == Some(&large));
    assert_eq!(sftp.held.get(), 0);

    let handle = open(&mut sftp, "notes", READ).unwrap();
    let mut read = |offset: usize, length: usize| {
        let answer = ask(&mut sftp, 5, |m| {
            u64_(m.string(&handle), offset as u64).u32(length as u32)
        });
        match answer.0[0] {
            DATA => Ok(Reader(&answer.0[5..]).string().unwrap().to_vec()),
            _ => Err(code(answer)),
        }
    };
    for (i, part) in large.chunks(MAX_READ).enumerate() {
        assert!(read(i * MAX_READ, MAX_READ).as_deref() == Ok(part));
    }
    assert_eq!(read(large.len(), 1), Err(STATUS_END));
    assert_eq!(read(0, 1), Err(STATUS_FAILURE));
    close(&mut sftp, &handle);
    // From somewhere in it, as to go on with a copy that broke off.
    let handle = open(&mut sftp, "notes", READ).unwrap();
    let answer = ask(&mut sftp, 5, |m| u64_(m.string(&handle), 3_000_000).u32(100));
    assert_eq!(answer.0, reply(DATA, 7).string(&large[3_000_000..][..100]).0);
}

#[test]
fn a_large_file_is_whole_or_not_saved() {
    let (mut sftp, files) = session();
    // One that leaves a gap, one that goes back, and one that goes back to
    // be made shorter.
    let start = bytes(MAX_MESSAGE / 2);
    for case in 0..3 {
        let handle = open(&mut sftp, "notes", UPLOAD).unwrap();
        for i in 0..20 {
            let offset = (i * start.len()) as u64;
            assert_eq!(write(&mut sftp, &handle, offset, &start), STATUS_OK);
        }
        let answer = match case {
            0 => write(&mut sftp, &handle, u64::MAX, b"x"),
            1 => write(&mut sftp, &handle, 0, b"x"),
            _ => code(ask(&mut sftp, 10, |m| {
                u64_(m.string(&handle).u32(ATTRIBUTE_SIZE), 1)
            })),
        };
        assert_eq!(answer, STATUS_FAILURE);
        assert_eq!(close(&mut sftp, &handle), STATUS_FAILURE);
        assert_eq!(files.0.borrow()["user/notes"], Some(b"some notes".to_vec()));
        assert_eq!(sftp.held.get(), 0);
    }
    // One that is removed while it is copied does not come back.
    let handle = open(&mut sftp, "notes", UPLOAD).unwrap();
    for i in 0..20 {
        write(&mut sftp, &handle, (i * start.len()) as u64, &start);
    }
    assert_eq!(code(ask(&mut sftp, 13, |m| m.string(b"notes"))), STATUS_OK);
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert!(!files.0.borrow().contains_key("user/notes"));
}

/// `scp` opens the file it replaces without saying that nothing of it stays,
/// and sets its size when it has written all of it.
#[test]
fn a_file_is_replaced_in_place() {
    let (mut sftp, files) = session();
    let sizes = [3 << 20, 2 << 20, 5 << 20, 10, 2 << 20];
    for (i, size) in sizes.into_iter().enumerate() {
        let data: Vec<_> = bytes(size).iter().map(|b| b ^ i as u8).collect();
        let old = files.0.borrow()["user/notes"].clone();
        let handle = open(&mut sftp, "notes", OPEN_WRITE | OPEN_CREATE).unwrap();
        for (i, part) in data.chunks(MAX_READ).enumerate() {
            assert_eq!(write(&mut sftp, &handle, (i * MAX_READ) as u64, part), STATUS_OK);
        }
        assert!(files.0.borrow()["user/notes"] == old);
        let resize = |m: Writer| u64_(m.string(&handle).u32(ATTRIBUTE_SIZE), size as u64);
        assert_eq!(code(ask(&mut sftp, 10, resize)), STATUS_OK);
        assert_eq!(close(&mut sftp, &handle), STATUS_OK);
        assert!(files.0.borrow()["user/notes"].as_ref() == Some(&data));
        assert_eq!(sftp.held.get(), 0);
    }
}

#[test]
fn a_part_of_a_large_file_cannot_change() {
    let (mut sftp, files) = session();
    let large = Some(bytes(2 << 20));
    files.0.borrow_mut().insert("user/large".into(), large.clone());
    for also in [READ, OPEN_APPEND] {
        assert_eq!(open(&mut sftp, "large", also | OPEN_WRITE), Err(STATUS_FAILURE));
    }
    // Its start, and then not its rest.
    let handle = open(&mut sftp, "large", OPEN_WRITE).unwrap();
    assert_eq!(write(&mut sftp, &handle, 0, b"start"), STATUS_OK);
    let answer = ask(&mut sftp, 17, |m| m.string(b"large"));
    assert_eq!(answer.0, reply(ATTRIBUTES, 7).attributes(Some(2 << 20)).0);
    assert_eq!(open(&mut sftp, "large", READ), Err(STATUS_FAILURE));
    let resize = |m: Writer| u64_(m.string(&handle).u32(ATTRIBUTE_SIZE), 6);
    assert_eq!(code(ask(&mut sftp, 10, resize)), STATUS_FAILURE);
    assert_eq!(close(&mut sftp, &handle), STATUS_FAILURE);
    // Something in the middle.
    let handle = open(&mut sftp, "large", OPEN_WRITE).unwrap();
    assert_eq!(write(&mut sftp, &handle, 1, b"x"), STATUS_FAILURE);
    assert_eq!(close(&mut sftp, &handle), STATUS_FAILURE);
    // Nothing.
    let handle = open(&mut sftp, "large", OPEN_WRITE).unwrap();
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert!(files.0.borrow()["user/large"] == large);
    assert_eq!(sftp.held.get(), 0);
}

#[test]
fn clients_keep_only_so_much() {
    let (mut sftp, files) = session();
    let handle = open(&mut sftp, "notes", UPLOAD).unwrap();
    let others = MAX_HELD;
    sftp.held.set(others);
    assert_eq!(write(&mut sftp, &handle, 0, b"x"), STATUS_FAILURE);
    sftp.held.set(0);
    assert_eq!(write(&mut sftp, &handle, 0, b"x"), STATUS_OK);
    // It is not whole.
    assert_eq!(close(&mut sftp, &handle), STATUS_FAILURE);
    assert_eq!(files.0.borrow()["user/notes"], Some(b"some notes".to_vec()));
}

#[test]
fn only_so_many_files_can_be_open() {
    let (mut sftp, _) = session();
    let handles: Vec<_> = (0..MAX_OPEN)
        .map(|_| open(&mut sftp, "notes", READ).unwrap())
        .collect();
    assert_eq!(open(&mut sftp, "notes", READ), Err(STATUS_FAILURE));
    close(&mut sftp, &handles[3]);
    assert_eq!(open(&mut sftp, "notes", READ), Ok(handles[3].clone()));
}

#[test]
fn what_is_not_there_is_not_found() {
    let (mut sftp, _) = session();
    assert_eq!(open(&mut sftp, "other", READ), Err(STATUS_NO_FILE));
    assert_eq!(open(&mut sftp, "other/new", UPLOAD), Err(STATUS_NO_FILE));
    assert_eq!(open(&mut sftp, "notes/new", UPLOAD), Err(STATUS_NO_FILE));
    assert_eq!(open(&mut sftp, "/app/todo/new", UPLOAD), Err(STATUS_NO_FILE));
    assert_eq!(open(&mut sftp, "apps", UPLOAD), Err(STATUS_FAILURE));
    assert_eq!(
        open(&mut sftp, "notes", UPLOAD | OPEN_EXCLUSIVE),
        Err(STATUS_FAILURE)
    );
}

#[test]
fn a_folder_is_listed_to_its_end() {
    let (mut sftp, _) = session();
    for (path, names) in [("/", vec!["system", "user"]), (".", vec!["apps", "notes"])] {
        let answer = ask(&mut sftp, 11, |m| m.string(path.as_bytes()));
        let handle = Reader(&answer.0[5..]).string().unwrap().to_vec();
        let answer = ask(&mut sftp, 12, |m| m.string(&handle));
        let mut fields = Reader(&answer.0[5..]);
        let count = fields.u32().unwrap();
        let listed: Vec<_> = (0..count)
            .map(|_| {
                let name = String::from_utf8(fields.string().unwrap().to_vec()).unwrap();
                assert!(fields.string().unwrap().ends_with(name.as_bytes()));
                fields.size().unwrap();
                fields.u32().unwrap();
                name
            })
            .collect();
        assert_eq!(listed, names);
        assert_eq!(code(ask(&mut sftp, 12, |m| m.string(&handle))), STATUS_END);
    }
}

#[test]
fn folders_and_files_are_made_moved_and_removed() {
    let (mut sftp, files) = session();
    let mut on = |kind, path: &str| code(ask(&mut sftp, kind, |m| m.string(path.as_bytes()).u32(0)));
    let (remove, make_folder, remove_folder) = (13, 14, 15);
    assert_eq!(on(make_folder, "old"), STATUS_OK);
    assert_eq!(on(remove, "old"), STATUS_FAILURE);
    assert_eq!(on(remove_folder, "notes"), STATUS_FAILURE);
    assert_eq!(on(remove_folder, "old"), STATUS_OK);
    // The zones stay.
    assert_eq!(on(remove_folder, "/user"), STATUS_FAILURE);
    assert_eq!(on(make_folder, "/new"), STATUS_FAILURE);
    assert_eq!(rename(&mut sftp, "notes", "apps/notes"), STATUS_OK);
    let paths: Vec<_> = files.0.borrow().keys().cloned().collect();
    assert_eq!(paths, ["user/apps", "user/apps/notes"]);
}

#[test]
fn a_file_does_not_take_the_name_of_a_folder_that_is_missing() {
    let (mut sftp, files) = session();
    for path in ["missing/", "missing/.", "missing/x/.."] {
        assert_eq!(open(&mut sftp, path, UPLOAD), Err(STATUS_NO_FILE));
    }
    assert_eq!(open(&mut sftp, "notes/", READ), Err(STATUS_FAILURE));
    assert_eq!(rename(&mut sftp, "notes", "missing/"), STATUS_NO_FILE);
    assert_eq!(rename(&mut sftp, "apps", "programs/"), STATUS_OK);
    let paths: Vec<_> = files.0.borrow().keys().cloned().collect();
    assert_eq!(paths, ["user/notes", "user/programs"]);
}

#[test]
fn what_is_appended_goes_to_the_end() {
    let (mut sftp, files) = session();
    let handle = open(&mut sftp, "notes", OPEN_WRITE | OPEN_CREATE | OPEN_APPEND).unwrap();
    assert_eq!(write(&mut sftp, &handle, 0, b", and"), STATUS_OK);
    assert_eq!(write(&mut sftp, &handle, 0, b" more"), STATUS_OK);
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert_eq!(
        files.0.borrow()["user/notes"],
        Some(b"some notes, and more".to_vec())
    );
}

#[test]
fn a_file_is_there_before_it_is_saved() {
    let (mut sftp, files) = session();
    let handle = open(&mut sftp, "new", UPLOAD).unwrap();
    write(&mut sftp, &handle, 0, b"abc");
    let answer = ask(&mut sftp, 17, |m| m.string(b"new"));
    assert_eq!(answer.0, reply(ATTRIBUTES, 7).attributes(Some(3)).0);
    let permissions = |m: Writer| m.string(b"new").u32(ATTRIBUTE_PERMISSIONS).u32(0o644);
    assert_eq!(code(ask(&mut sftp, 9, permissions)), STATUS_OK);
    let reader = open(&mut sftp, "new", READ).unwrap();
    let part = ask(&mut sftp, 5, |m| u64_(m.string(&reader), 0).u32(6));
    assert_eq!(part.0, reply(DATA, 7).string(b"abc").0);
    close(&mut sftp, &reader);

    // It is saved where it was moved to, but not over another file.
    assert_eq!(rename(&mut sftp, "new", "notes"), STATUS_FAILURE);
    assert_eq!(rename(&mut sftp, "notes", "new"), STATUS_FAILURE);
    assert_eq!(rename(&mut sftp, "new", "missing/new"), STATUS_NO_FILE);
    assert_eq!(rename(&mut sftp, "new", "apps/new"), STATUS_OK);
    assert_eq!(rename(&mut sftp, "new", "other"), STATUS_NO_FILE);
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert_eq!(files.0.borrow()["user/apps/new"], Some(b"abc".to_vec()));
    assert!(!files.0.borrow().contains_key("user/new"));
}

#[test]
fn an_open_file_moves_and_goes_with_its_name() {
    let (mut sftp, files) = session();
    let handle = open(&mut sftp, "notes", UPLOAD).unwrap();
    write(&mut sftp, &handle, 0, b"changed");
    assert_eq!(rename(&mut sftp, "notes", "moved"), STATUS_OK);
    assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    assert_eq!(files.0.borrow()["user/moved"], Some(b"changed".to_vec()));

    // One that is removed does not come back, whether it was saved or not.
    for path in ["moved", "new"] {
        let handle = open(&mut sftp, path, UPLOAD).unwrap();
        let remove = |m: Writer| m.string(path.as_bytes());
        assert_eq!(code(ask(&mut sftp, 13, remove)), STATUS_OK);
        assert_eq!(write(&mut sftp, &handle, 0, b"late"), STATUS_OK);
        assert_eq!(close(&mut sftp, &handle), STATUS_OK);
    }
    let paths: Vec<_> = files.0.borrow().keys().cloned().collect();
    assert_eq!(paths, ["user/apps"]);
    assert_eq!(sftp.held.get(), 0);
}

#[test]
fn paths_start_in_the_users_zone() {
    let (mut sftp, _) = session();
    for (path, full) in [
        (".", "/user"),
        ("a//b/", "/user/a/b"),
        ("../../..", "/"),
        ("/system", "/system"),
    ] {
        let answer = ask(&mut sftp, 16, |m| m.string(path.as_bytes()));
        let mut fields = Reader(&answer.0[9..]);
        assert_eq!(fields.string().unwrap(), full.as_bytes());
    }
}

#[test]
fn bad_messages_are_answered_or_end_the_session() {
    let (mut sftp, _) = session();
    // An open without a path, and a request that version 3 does not have.
    assert_eq!(code(ask(&mut sftp, 3, |m| m)), STATUS_BAD_MESSAGE);
    assert_eq!(code(ask(&mut sftp, 200, |m| m)), STATUS_UNSUPPORTED);
    sftp.input(&[0xff; 4]);
    assert!(block_on(sftp.answer()).is_err());
}
