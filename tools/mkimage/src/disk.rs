//! `squire-mkimage disk`: a fresh Squire disk image, an ext4 file system
//! (made by `mke2fs` from e2fsprogs, with the options the store expects)
//! with Squire's store on it and files put in its zones by the store's own
//! code, as the device would write them.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use squire_store::{Disk, SECTOR_SIZE, Store, Zone, layout::MKE2FS_ARGS};
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};

/// How big disks are, in MiB, unless `--size` says otherwise. The file is
/// sparse, so the space the host gives it is what is written.
pub const DEFAULT_MIB: u64 = 256;

/// A disk image file, for the store.
struct FileDisk(fs::File, u64);

impl Disk for FileDisk {
    fn sectors(&self) -> u64 {
        self.1 / SECTOR_SIZE as u64
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        self.0
            .seek(SeekFrom::Start(sector * SECTOR_SIZE as u64))
            .map_err(|e| e.to_string())?;
        self.0.read_exact(buf).map_err(|e| e.to_string())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        self.0
            .seek(SeekFrom::Start(sector * SECTOR_SIZE as u64))
            .map_err(|e| e.to_string())?;
        self.0.write_all(data).map_err(|e| e.to_string())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.0.sync_data().map_err(|e| e.to_string())
    }
}

/// Where a file goes: `user/PATH`, `system/PATH` or `apps/NAME/PATH`.
pub fn parse_place(path: &str) -> Result<(Zone, &str)> {
    let place = match path.split_once('/') {
        Some(("user", rest)) => (Zone::User, rest),
        Some(("system", rest)) => (Zone::System, rest),
        Some(("apps", rest)) if let Some((app, rest)) = rest.split_once('/') => (Zone::App(app.into()), rest),
        _ => bail!("{path} is not user/PATH, system/PATH or apps/NAME/PATH"),
    };
    Ok(place)
}

/// A folder to make, at a place, with labels for the files made in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub place: String,
    pub labels: Vec<String>,
}

/// A folder as `--folder` gives it: `PLACE` or `PLACE=LABEL,...`.
pub fn parse_folder(spec: &str) -> Result<Folder> {
    let (place, labels) = match spec.split_once('=') {
        Some((place, labels)) => (place, labels.split(',').map(String::from).collect()),
        None => (spec, Vec::new()),
    };
    parse_place(place)?;
    squire_store::layout::check_labels(&labels).map_err(|e| Error::msg(e.0))?;
    Ok(Folder {
        place: place.into(),
        labels,
    })
}

/// Make the disk image `out`, `mib` MiB, with each of `folders` (and the
/// folders on the way to it), then each of `files` (contents) at its
/// place.
pub fn build(out: &Path, mib: u64, folders: &[Folder], files: &[(String, Vec<u8>)]) -> Result<()> {
    let tmp = out.with_extension("img.tmp");
    let _ = fs::remove_file(&tmp);
    let mke2fs = find("mke2fs").context("mke2fs not found: install e2fsprogs")?;
    let status = Command::new(&mke2fs)
        .args(MKE2FS_ARGS)
        .arg(&tmp)
        .arg(format!("{mib}M"))
        .status()
        .with_context(|| format!("running {}", mke2fs.display()))?;
    if !status.success() {
        bail!("{} failed: {status}", mke2fs.display());
    }
    let file = fs::OpenOptions::new().read(true).write(true).open(&tmp)?;
    let size = file.metadata()?.len();
    let mut store = Store::open(Box::new(FileDisk(file, size))).map_err(|e| Error::msg(e.0))?;
    for folder in folders {
        let (zone, path) = parse_place(&folder.place)?;
        let mut place = store.zone(zone).map_err(|e| Error::msg(e.0))?;
        for name in path.split('/') {
            place = place.join(name).map_err(|e| Error::msg(e.0))?;
            if store.kind(&place).map_err(|e| Error::msg(e.0))?.is_none() {
                store.create_folder(&place).map_err(|e| Error::msg(e.0))?;
            }
        }
        store
            .add_labels(&place, &folder.labels)
            .map_err(|e| Error::msg(format!("labeling {}: {}", folder.place, e.0)))?;
    }
    for (path, data) in files {
        let (zone, path) = parse_place(path)?;
        let zone = store.zone(zone).map_err(|e| Error::msg(e.0))?;
        // Make the folders on the way.
        let mut folder = zone.clone();
        let names: Vec<&str> = path.split('/').collect();
        for name in &names[..names.len() - 1] {
            folder = folder.join(name).map_err(|e| Error::msg(e.0))?;
            if store.kind(&folder).map_err(|e| Error::msg(e.0))?.is_none() {
                store.create_folder(&folder).map_err(|e| Error::msg(e.0))?;
            }
        }
        let place = zone.join(path).map_err(|e| Error::msg(e.0))?;
        store
            .write(&place, data)
            .map_err(|e| Error::msg(format!("writing {path}: {}", e.0)))?;
    }
    drop(store);
    fs::rename(&tmp, out)?;
    Ok(())
}

/// An e2fsprogs tool: on the `PATH`, in `/sbin` (Debian puts them there,
/// not always on a user's `PATH`) or where Homebrew keeps them.
pub fn find(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(
            [
                "/sbin",
                "/usr/sbin",
                "/opt/homebrew/opt/e2fsprogs/sbin",
                "/usr/local/opt/e2fsprogs/sbin",
            ]
            .map(PathBuf::from),
        )
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_name_a_zone() {
        assert_eq!(
            parse_place("user/apps/hello.wasm").unwrap(),
            (Zone::User, "apps/hello.wasm")
        );
        assert_eq!(parse_place("system/x").unwrap(), (Zone::System, "x"));
        assert_eq!(
            parse_place("apps/notes/a/b").unwrap(),
            (Zone::App("notes".into()), "a/b")
        );
        for bad in ["user", "apps/notes", "other/x"] {
            assert!(parse_place(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn folders_name_a_place_and_labels() {
        assert_eq!(
            parse_folder("user/Contacts=user:contacts").unwrap(),
            Folder {
                place: "user/Contacts".into(),
                labels: vec!["user:contacts".into()]
            }
        );
        assert_eq!(
            parse_folder("user/Documents").unwrap().labels,
            Vec::<String>::new()
        );
        assert!(parse_folder("user/X=Not a label").is_err());
        assert!(parse_folder("nowhere=a").is_err());
    }
}
