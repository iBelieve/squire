//! What the tests that check disks with other tools share.

// Each test file uses some of it.
#![allow(dead_code)]

use squire_store::MKE2FS_ARGS;
use std::collections::BTreeMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The disks the tests make: small, so that `e2fsck` is quick.
pub const DISK_MIB: usize = 64;

/// The store's WebAssembly, from its source.
pub fn store_wasm() -> Vec<u8> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = lang::package::Source::load(&root.join("system/store")).unwrap();
    lang::wit::component(source, &root.join("wit")).unwrap()
}

/// e2fsprogs, and a folder for a test's files.
pub struct Judges {
    pub mke2fs: PathBuf,
    pub e2fsck: PathBuf,
    pub debugfs: PathBuf,
    pub dir: PathBuf,
}

/// Write `image` to `path` as a sparse file: only its blocks that are not
/// all zeros. The disks are mostly empty, and the crash test checks
/// hundreds of them: writing each whole made the test I/O-bound (8 minutes
/// on a CI runner, rather than one).
pub fn write_sparse(path: &Path, image: &[u8]) {
    const BLOCK: usize = 4096;
    // Comparing whole blocks is much quicker than looking at each byte.
    const ZEROS: [u8; BLOCK] = [0; BLOCK];
    let mut file = std::fs::File::create(path).unwrap();
    file.set_len(image.len() as u64).unwrap();
    for (i, block) in image.chunks(BLOCK).enumerate() {
        if *block != ZEROS[..block.len()] {
            file.seek(SeekFrom::Start((i * BLOCK) as u64)).unwrap();
            file.write_all(block).unwrap();
        }
    }
}

/// Find the tools `names`, of the packages `packages`, and a folder for the
/// files of `test`; or skip it (`None`).
pub fn tools<const N: usize>(
    test: &str,
    packages: &str,
    names: [&str; N],
) -> Option<([PathBuf; N], PathBuf)> {
    let paths = std::env::var("PATH").unwrap_or_default();
    let folders: Vec<PathBuf> = std::env::split_paths(&paths)
        .chain(
            [
                "/sbin",
                "/usr/sbin",
                "/opt/homebrew/opt/e2fsprogs/sbin",
                "/usr/local/opt/e2fsprogs/sbin",
            ]
            .map(PathBuf::from),
        )
        .collect();
    let found = names.map(|name| folders.iter().map(|dir| dir.join(name)).find(|p| p.is_file()));
    if found.iter().any(Option::is_none) {
        let names = names.join(", ");
        if std::env::var("SQUIRE_REQUIRE_JUDGES").as_deref() == Ok("1") {
            panic!("{names} are needed ({packages})");
        }
        eprintln!("skipping: not all of {names} found (install {packages})");
        return None;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    std::fs::create_dir_all(&dir).unwrap();
    Some((found.map(Option::unwrap), dir))
}

/// Find e2fsprogs, or skip (`None`).
pub fn judges(test: &str) -> Option<Judges> {
    let ([mke2fs, e2fsck, debugfs], dir) = tools(test, "e2fsprogs", ["mke2fs", "e2fsck", "debugfs"])?;
    Some(Judges {
        mke2fs,
        e2fsck,
        debugfs,
        dir,
    })
}

impl Judges {
    /// A fresh disk, as `squire-mkimage` makes them (but empty).
    pub fn mkfs(&self) -> Vec<u8> {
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

    /// Run the debugfs command `command`, which may write, on `disk`:
    /// what it said.
    pub fn debugfs(&self, disk: &Path, command: &str) -> String {
        let out = Command::new(&self.debugfs)
            .args(["-w", "-R", command])
            .arg(disk)
            .output()
            .unwrap();
        // It exits with 0 whatever happens, and says its version on stderr.
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(said.lines().count(), 1, "debugfs {command}: {said}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Fail unless the blobs on `image` are those that versions use, of files
    /// in zones and in the trash, each with the number of these as its count.
    pub fn check_blobs(&self, image: &[u8], what: &str) {
        let disk = self.dir.join("blobs.img");
        write_sparse(&disk, image);
        let out = self.dir.join("squire");
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir(&out).unwrap();
        self.debugfs_all(
            &disk,
            &["blobs", "zones", "trash"].map(|f| format!("rdump /squire/{f} {}", out.display())),
        );
        let mut used = BTreeMap::new();
        for folder in ["zones", "trash"] {
            for file in files_in(&out.join(folder)) {
                let text = std::fs::read(file).unwrap();
                // Unversioned files use no blobs.
                if !text.starts_with(b"squire-file ") {
                    continue;
                }
                for line in String::from_utf8(text).unwrap().lines().skip(1) {
                    let hash = line.split(' ').nth(1).unwrap().to_string();
                    *used.entry(hash).or_insert(0) += 1;
                }
            }
        }
        let blobs: Vec<String> = files_in(&out.join("blobs"))
            .iter()
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        let counts = self.debugfs_all(
            &disk,
            &blobs
                .iter()
                .map(|hash| format!("ea_get /squire/blobs/{}/{hash} user.squire.uses", &hash[..2]))
                .collect::<Vec<_>>(),
        );
        // A line `user.squire.uses (1) = "2"` for each.
        let counts = counts
            .lines()
            .filter_map(|line| line.strip_prefix("user.squire.uses ")?.split('"').nth(1))
            .map(|count| count.parse().unwrap());
        let kept: BTreeMap<String, i32> = blobs.iter().cloned().zip(counts).collect();
        assert_eq!(kept.len(), blobs.len(), "{what}: a blob has no count");
        assert_eq!(
            kept, used,
            "{what}: blobs and their counts, and the uses there are"
        );
        let aside = self.names_in(&disk, "/squire/tmp");
        assert!(
            !aside.iter().any(|name| name.starts_with("read-")),
            "{what}: {aside:?} are left of blobs that were read"
        );
    }

    /// The names in the folder `folder` of `disk`.
    pub fn names_in(&self, disk: &Path, folder: &str) -> Vec<String> {
        // A line `/INODE/MODE/UID/GID/NAME/SIZE/` for each.
        self.debugfs_all(disk, &[format!("ls -p {folder}")])
            .lines()
            .filter_map(|line| line.strip_prefix('/')?.split('/').nth(4))
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .map(String::from)
            .collect()
    }

    /// What the debugfs commands `commands` print about `disk`.
    fn debugfs_all(&self, disk: &Path, commands: &[String]) -> String {
        let list = self.dir.join("commands");
        std::fs::write(&list, commands.join("\n")).unwrap();
        let out = Command::new(&self.debugfs)
            .arg("-f")
            .args([&list, disk])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    /// Run `e2fsck -fn` on `image`, and fail with its output unless it
    /// finds nothing wrong. First, if `recover`, let it recover the journal
    /// as Linux would on mount.
    pub fn check(&self, image: &[u8], recover: bool, what: &str) {
        let path = self.dir.join("check.img");
        write_sparse(&path, image);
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

/// The files in `folder` and the folders in it.
fn files_in(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(files_in(&path));
        } else {
            files.push(path);
        }
    }
    files
}

/// FNV-1a of `data`.
pub fn sum(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf29ce484222325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

/// Bytes that are not all alike, `len` of them, different for each `seed`.
pub fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + i / 4096) as u8) ^ seed).collect()
}
