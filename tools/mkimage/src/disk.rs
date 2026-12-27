//! `squire-mkimage disk`: a fresh Squire disk image, with one partition: an
//! ext4 file system (made by `mke2fs` from e2fsprogs, with the options the
//! store expects) with files put in its zones by the store itself, which
//! runs here as it does on the device.

use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gpt;
use squire_store::{Disk, MKE2FS_ARGS, Program, SECTOR_SIZE, Store, Zone};
use wasmtime::error::Context;
use wasmtime::{Error, Result, bail};

/// How big Squire's partition is, in MiB, unless `--size` says otherwise. The
/// file is sparse, so the space the host gives it is what is written.
pub const DEFAULT_MIB: u64 = 256;

/// Squire's partition of a disk image file, for the store.
struct FileDisk {
    file: fs::File,
    /// Where the partition starts and how long it is, in bytes.
    start: u64,
    size: u64,
}

impl FileDisk {
    /// Go to `sector` of the partition, to read or write `len` bytes there.
    fn seek(&mut self, sector: u64, len: usize) -> Result<(), String> {
        let at = sector * SECTOR_SIZE as u64;
        if at + len as u64 > self.size {
            return Err("past the end of the partition".into());
        }
        self.file
            .seek(SeekFrom::Start(self.start + at))
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

impl Disk for FileDisk {
    fn sectors(&self) -> u64 {
        self.size / SECTOR_SIZE as u64
    }

    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        self.seek(sector, buf.len())?;
        self.file.read_exact(buf).map_err(|e| e.to_string())
    }

    fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), String> {
        self.seek(sector, data.len())?;
        self.file.write_all(data).map_err(|e| e.to_string())
    }

    fn flush(&mut self) -> Result<(), String> {
        self.file.sync_data().map_err(|e| e.to_string())
    }
}

/// Where a file goes: `user/PATH`, `system/PATH` or `apps/NAME/PATH`.
pub fn parse_place(path: &str) -> Result<(Zone<'_>, &str)> {
    let place = match path.split_once('/') {
        Some(("user", rest)) => (Zone::User, rest),
        Some(("system", rest)) => (Zone::System, rest),
        Some(("apps", rest)) if let Some((app, rest)) = rest.split_once('/') => (Zone::App(app), rest),
        _ => bail!("{path} is not user/PATH, system/PATH or apps/NAME/PATH"),
    };
    Ok(place)
}

/// Make the disk image `out`, with a partition of `mib` MiB for Squire, and each of `files` (contents)
/// at its place, by `store`, the store's WebAssembly.
pub fn build(out: &Path, mib: u64, store: &[u8], files: &[(String, Vec<u8>)]) -> Result<()> {
    let tmp = out.with_extension("img.tmp");
    let partition = gpt::write(&fs::File::create(&tmp)?, mib)?;
    let mke2fs = find("mke2fs").context("mke2fs not found: install e2fsprogs")?;
    let status = Command::new(&mke2fs)
        .args(MKE2FS_ARGS)
        .arg("-E")
        .arg(format!("offset={}", partition.start))
        .arg(&tmp)
        .arg(format!("{mib}M"))
        .status()
        .with_context(|| format!("running {}", mke2fs.display()))?;
    if !status.success() {
        bail!("{} failed: {status}", mke2fs.display());
    }
    let file = fs::OpenOptions::new().read(true).write(true).open(&tmp)?;
    let clock = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |t| t.as_secs())
    };
    let mut store = Store::on(
        &Program::new(store)?,
        Box::new(FileDisk {
            file,
            start: partition.start,
            size: partition.end - partition.start,
        }),
        Box::new(clock),
    )?;
    for (path, data) in files {
        let (zone, path) = parse_place(path)?;
        // Make the folders on the way.
        for (i, _) in path.match_indices('/') {
            if store.entries(zone, &path[..i]).is_err() {
                store
                    .create_folder(zone, &path[..i])
                    .map_err(|e| Error::msg(format!("making the folder {}: {e}", &path[..i])))?;
            }
        }
        store
            .write(zone, path, data)
            .map_err(|e| Error::msg(format!("writing {path}: {e}")))?;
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
            (Zone::App("notes"), "a/b")
        );
        for bad in ["user", "apps/notes", "other/x"] {
            assert!(parse_place(bad).is_err(), "{bad}");
        }
    }
}
