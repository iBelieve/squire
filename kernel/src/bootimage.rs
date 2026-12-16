//! The boot image: a tar archive (POSIX ustar) that the boot loader places
//! in memory next to the kernel, as an initrd. `tools/mkimage` builds it.
//!
//! It holds the precompiled compiler component and the WebAssembly to run.
//! Only regular files are read; everything else in the archive is skipped.

use core::fmt;

const BLOCK: usize = 512;

/// One file in the boot image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct File<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The archive ends in the middle of a header or a file.
    Truncated,
    /// A header's checksum does not match.
    BadChecksum { offset: usize },
    /// A header field is not what ustar allows.
    BadHeader { offset: usize },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Truncated => write!(f, "boot image is truncated"),
            Error::BadChecksum { offset } => write!(f, "bad header checksum at offset {offset}"),
            Error::BadHeader { offset } => write!(f, "bad header at offset {offset}"),
        }
    }
}

/// A tar archive in memory.
#[derive(Clone, Copy)]
pub struct BootImage<'a> {
    bytes: &'a [u8],
}

impl<'a> BootImage<'a> {
    pub fn new(bytes: &'a [u8]) -> BootImage<'a> {
        BootImage { bytes }
    }

    /// The regular files in the image, in archive order.
    pub fn files(&self) -> Files<'a> {
        Files {
            bytes: self.bytes,
            offset: 0,
            done: false,
        }
    }

    /// Find a file by its path in the archive.
    pub fn file(&self, name: &str) -> Result<Option<&'a [u8]>, Error> {
        for file in self.files() {
            let file = file?;
            if file.name == name {
                return Ok(Some(file.data));
            }
        }
        Ok(None)
    }
}

pub struct Files<'a> {
    bytes: &'a [u8],
    offset: usize,
    done: bool,
}

impl<'a> Iterator for Files<'a> {
    type Item = Result<File<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            match self.next_entry() {
                Ok(Some((typeflag, file))) if typeflag == b'0' || typeflag == 0 => return Some(Ok(file)),
                Ok(Some(_)) => continue,
                Ok(None) => self.done = true,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
        None
    }
}

impl<'a> Files<'a> {
    /// The next archive entry and its type flag, or `None` at the end.
    fn next_entry(&mut self) -> Result<Option<(u8, File<'a>)>, Error> {
        let offset = self.offset;
        // An archive ends with zero blocks, or simply at the end of the data.
        let Some(header) = self.bytes.get(offset..offset + BLOCK) else {
            return if offset >= self.bytes.len() {
                Ok(None)
            } else {
                Err(Error::Truncated)
            };
        };
        if header.iter().all(|&b| b == 0) {
            return Ok(None);
        }

        let bad = Error::BadHeader { offset };
        let stored = octal(&header[148..156]).ok_or(bad)?;
        let actual: u64 = header
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    u64::from(b' ')
                } else {
                    u64::from(b)
                }
            })
            .sum();
        if stored != actual {
            return Err(Error::BadChecksum { offset });
        }

        let size = usize::try_from(octal(&header[124..136]).ok_or(bad)?).map_err(|_| bad)?;
        let typeflag = header[156];
        let name = c_str(&header[0..100]).ok_or(bad)?;
        let prefix = if &header[257..262] == b"ustar" {
            c_str(&header[345..500]).ok_or(bad)?
        } else {
            ""
        };
        if !prefix.is_empty() {
            // Long paths split across `prefix` and `name` are not needed
            // for the boot image, so they are not supported.
            return Err(bad);
        }

        let start = offset + BLOCK;
        let data = start
            .checked_add(size)
            .and_then(|end| self.bytes.get(start..end))
            .ok_or(Error::Truncated)?;
        self.offset = start + size.div_ceil(BLOCK) * BLOCK;
        Ok(Some((typeflag, File { name, data })))
    }
}

/// A NUL-padded octal number, as in tar headers.
fn octal(field: &[u8]) -> Option<u64> {
    let digits = field.split(|&b| b == 0 || b == b' ').find(|s| !s.is_empty())?;
    digits.iter().try_fold(0u64, |acc, &d| match d {
        b'0'..=b'7' => acc.checked_mul(8)?.checked_add(u64::from(d - b'0')),
        _ => None,
    })
}

/// A NUL-terminated (or full-width) UTF-8 string field.
fn c_str(field: &[u8]) -> Option<&str> {
    let len = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    core::str::from_utf8(&field[..len]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// Build a ustar archive like `tools/mkimage` does.
    fn archive(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for &(name, typeflag, data) in entries {
            let mut header = [0u8; BLOCK];
            header[..name.len()].copy_from_slice(name.as_bytes());
            header[100..107].copy_from_slice(b"0000644");
            header[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
            header[156] = typeflag;
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            header[148..156].fill(b' ');
            let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
            header[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
            out.extend_from_slice(&header);
            out.extend_from_slice(data);
            out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
        }
        out.resize(out.len() + 2 * BLOCK, 0);
        out
    }

    #[test]
    fn lists_regular_files() {
        let tar = archive(&[
            ("compiler.cwasm", b'0', b"compiled"),
            ("apps/", b'5', b""),
            ("apps/hello.wasm", b'0', &[0, b'a', b's', b'm']),
        ]);
        let image = BootImage::new(&tar);
        let files: Vec<_> = image.files().collect::<Result<_, _>>().unwrap();
        assert_eq!(
            files,
            [
                File {
                    name: "compiler.cwasm",
                    data: b"compiled"
                },
                File {
                    name: "apps/hello.wasm",
                    data: b"\0asm"
                },
            ]
        );
        assert_eq!(image.file("apps/hello.wasm"), Ok(Some(&b"\0asm"[..])));
        assert_eq!(image.file("missing"), Ok(None));
    }

    #[test]
    fn handles_block_sized_and_empty_files() {
        let big = [7u8; BLOCK];
        let tar = archive(&[("a", b'0', &big), ("b", b'0', b"")]);
        let files: Vec<_> = BootImage::new(&tar).files().collect::<Result<_, _>>().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].data, &big);
        assert_eq!(files[1].data, b"");
    }

    #[test]
    fn empty_archives_have_no_files() {
        assert_eq!(BootImage::new(&[]).files().count(), 0);
        assert_eq!(BootImage::new(&[0; 2 * BLOCK]).files().count(), 0);
    }

    #[test]
    fn rejects_bad_checksums() {
        let mut tar = archive(&[("a", b'0', b"data")]);
        tar[0] = b'b';
        assert_eq!(
            BootImage::new(&tar).file("a"),
            Err(Error::BadChecksum { offset: 0 })
        );
    }

    #[test]
    fn rejects_truncated_archives() {
        let tar = archive(&[("a", b'0', &[1; 600])]);
        assert_eq!(
            BootImage::new(&tar[..BLOCK + 100]).file("a"),
            Err(Error::Truncated)
        );
        assert_eq!(BootImage::new(&tar[..100]).file("a"), Err(Error::Truncated));
    }

    #[test]
    fn parses_octal_fields() {
        assert_eq!(octal(b"00000000017\0"), Some(15));
        assert_eq!(octal(b" 17 \0"), Some(15));
        assert_eq!(octal(b"0000009\0"), None);
        assert_eq!(octal(b"\0\0\0"), None);
    }
}
