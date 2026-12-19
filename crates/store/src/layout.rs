//! Where the object layer keeps things, and the format of its files:
//! shared with `squire-mkimage`, which lays out disk images on the host.

use crate::{Error, error};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use sha2::{Digest, Sha256};

/// Everything Squire keeps, under the file system's root.
pub const ROOT: &str = "/squire";
/// What says the disk has a Squire store, and its format's version.
pub const FORMAT: &str = "/squire/format";
/// The format's version, as [`FORMAT`] has it.
pub const FORMAT_TEXT: &str = "squire-store 1\n";
/// Blobs, in folders by the first two hex digits of their hash.
pub const BLOBS: &str = "/squire/blobs";
/// The zones.
pub const ZONES: &str = "/squire/zones";
/// The apps' zones, one folder each.
pub const APPS: &str = "/squire/zones/apps";
/// The compile cache.
pub const CACHE: &str = "/squire/compile-cache";
/// Unfinished writes.
pub const TMP: &str = "/squire/tmp";

/// The folders every store has.
pub const DIRS: [&str; 6] = [
    BLOBS,
    "/squire/zones/system",
    "/squire/zones/user",
    APPS,
    CACHE,
    TMP,
];

/// How `mke2fs` makes a Squire disk: ext4 with only the features Squire
/// writes (no metadata checksums or hashed folders yet), 4 KiB blocks, a
/// journal of 16 MiB, and a fixed UUID so that images are reproducible.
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
    "none,has_journal,ext_attr,resize_inode,filetype,extent,flex_bg,sparse_super,large_file,huge_file,dir_nlink,extra_isize",
    "-J",
    "size=16",
    "-U",
    "5e1f0c2a-7d1b-4c6e-9a3f-5157c0de0001",
];

/// The first line of a pointer file.
const POINTER_HEADER: &str = "squire-file 1";

/// One version of a file: its blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// SHA-256 of its contents, in lowercase hex.
    pub hash: String,
    /// Its size in bytes.
    pub size: u64,
}

impl Version {
    /// The version with contents `data`.
    pub fn of(data: &[u8]) -> Version {
        let mut hash = String::with_capacity(64);
        for byte in Sha256::digest(data) {
            let _ = write!(hash, "{byte:02x}");
        }
        Version {
            hash,
            size: data.len() as u64,
        }
    }
}

/// A pointer file: a file's versions, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pointer {
    pub versions: Vec<Version>,
}

impl Pointer {
    /// Its text: a header line, then a line per version with its hash and
    /// size.
    pub fn to_text(&self) -> String {
        let mut text = format!("{POINTER_HEADER}\n");
        for v in &self.versions {
            let _ = writeln!(text, "{} {}", v.hash, v.size);
        }
        text
    }

    pub fn parse(text: &[u8]) -> Result<Pointer, Error> {
        let corrupt = || error("a file's list of versions is corrupt");
        let text = core::str::from_utf8(text).map_err(|_| corrupt())?;
        let mut lines = text.lines();
        if lines.next() != Some(POINTER_HEADER) {
            return Err(corrupt());
        }
        let mut versions = Vec::new();
        for line in lines {
            let (hash, size) = line.split_once(' ').ok_or_else(corrupt)?;
            if !is_hash(hash) {
                return Err(corrupt());
            }
            versions.push(Version {
                hash: hash.into(),
                size: size.parse().map_err(|_| corrupt())?,
            });
        }
        Ok(Pointer { versions })
    }
}

/// The blob with hash `hash`: its folder, and its path.
pub fn blob_path(hash: &str) -> (String, String) {
    let fan = format!("{BLOBS}/{}", &hash[..2]);
    let path = format!("{fan}/{hash}");
    (fan, path)
}

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Fail unless `name` can name a file or folder: 1 to 255 bytes, no `/`
/// or NUL, and not `.` or `..`.
pub fn check_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(error(format!("{name:?} is not a name for a file or folder")));
    }
    if name.len() > 255 {
        return Err(error("a name is at most 255 bytes"));
    }
    if name.contains(['/', '\0']) {
        return Err(error("a name cannot have / or NUL in it"));
    }
    Ok(())
}

/// Fail unless `name` can name an app's zone: a name with no control
/// characters or `:`, since it goes into the zone's labels (`app:NAME`,
/// one per line).
pub fn check_app_name(name: &str) -> Result<(), Error> {
    check_name(name)?;
    if name.chars().any(|c| c.is_control() || c == ':') {
        return Err(error("an app's name cannot have control characters or : in it"));
    }
    Ok(())
}

/// The most labels a file or folder has.
pub const MAX_LABELS: usize = 32;

/// Fail unless every one of `labels` is a label (as `wit/taint.wit` says:
/// 1 to 64 lowercase letters, digits and `: . _ -`, starting with a
/// letter).
pub fn check_labels(labels: &[String]) -> Result<(), Error> {
    for label in labels {
        let valid = label.len() <= 64
            && label.starts_with(|c: char| c.is_ascii_lowercase())
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, ':' | '.' | '_' | '-'));
        if !valid {
            return Err(error(format!("{label:?} is not a label")));
        }
    }
    Ok(())
}

/// Fail unless `key` is a compile cache key: SHA-256 in lowercase hex.
pub fn check_cache_key(key: &str) -> Result<(), Error> {
    match is_hash(key) {
        true => Ok(()),
        false => Err(error("a compile cache key is 64 lowercase hex digits")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointers_round_trip() {
        let mut pointer = Pointer::default();
        assert_eq!(Pointer::parse(pointer.to_text().as_bytes()), Ok(pointer.clone()));
        pointer.versions.push(Version::of(b"hello"));
        pointer.versions.push(Version::of(b""));
        let text = pointer.to_text();
        assert!(text.starts_with(
            "squire-file 1\n2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824 5\n"
        ));
        assert_eq!(Pointer::parse(text.as_bytes()), Ok(pointer));
        for bad in [
            "",
            "squire-file 2\n",
            "squire-file 1\nabc 5\n",
            "squire-file 1\n2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824 x\n",
        ] {
            assert!(Pointer::parse(bad.as_bytes()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_cannot_lead_out() {
        for bad in ["", ".", "..", "a/b", "a\0", &"x".repeat(256)] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
        for good in ["a", "...", "hello.wasm", "Thesis (draft).md", "naïve"] {
            assert!(check_name(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn blobs_fan_out_by_their_first_two_digits() {
        let (fan, path) = blob_path("2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
        assert_eq!(fan, "/squire/blobs/2c");
        assert_eq!(
            path,
            "/squire/blobs/2c/2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
