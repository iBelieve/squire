//! What the tests that check disks with other tools share.

// Each test file uses some of it.
#![allow(dead_code)]

use squire_store::MKE2FS_ARGS;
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
