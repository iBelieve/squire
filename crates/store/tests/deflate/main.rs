//! `lib/deflate`, the compression library written in Squire, against the
//! real zlib: each has to read what the other makes, and both have to say
//! the same of damaged files.
//!
//! `program`, a Squire app compiled here, uses the library. The real zlib is
//! the one in Python (`judge.py`). Without it the tests are skipped, unless
//! SQUIRE_REQUIRE_JUDGES is 1.

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/machine.rs"]
mod machine;

use common::tools;
use machine::{Machine, Rng, run};
use squire_store::SECTOR_SIZE;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// The app that uses the library.
const PROGRAM: &str = "tests/deflate/program";

/// The real zlib, and a folder for a test's files.
struct Judge {
    python: PathBuf,
    dir: PathBuf,
}

impl Judge {
    /// Find it, or skip (`None`).
    fn find(test: &str) -> Option<Judge> {
        let ([python], dir) = tools(test, "python3", ["python3"])?;
        Some(Judge { python, dir })
    }

    fn command(&self, what: &str) -> Command {
        let mut command = Command::new(&self.python);
        command
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/deflate/judge.py"))
            .arg(what);
        command
    }

    /// The gzip files that zlib makes of `data`.
    fn make(&self, data: &[u8]) -> Vec<Vec<u8>> {
        let path = self.dir.join("made");
        std::fs::write(&path, data).unwrap();
        assert!(self.command("make").arg(&path).status().unwrap().success());
        let read = |i| std::fs::read(self.dir.join(format!("made.{i}"))).unwrap();
        (0..9).map(read).collect()
    }

    /// What zlib says is in each of `files`, or in the compressed data alone,
    /// to `inflate`: see `said`.
    fn read(&self, what: &str, files: &[Vec<u8>]) -> Vec<String> {
        let mut child = self
            .command(what)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut paths = String::new();
        for (i, file) in files.iter().enumerate() {
            let path = self.dir.join(format!("read.{i}"));
            std::fs::write(&path, file).unwrap();
            paths += &format!("{}\n", path.display());
        }
        child.stdin.take().unwrap().write_all(paths.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        let lines: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines.len(), files.len());
        lines
    }
}

/// What the judge prints of a file that holds `data`, or of a damaged one.
fn said(data: &Result<Vec<u8>, String>) -> String {
    match data {
        Ok(data) => format!("{} {}", data.len(), crc32(data)),
        Err(_) => "damaged".into(),
    }
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |sum, &byte| {
        (0..8).fold(sum ^ u32::from(byte), |sum, _| {
            sum >> 1 ^ if sum & 1 == 1 { 0xedb8_8320 } else { 0 }
        })
    })
}

/// What the library makes of `data`, given in parts of `part` bytes.
fn library(what: &str, data: &[u8], part: usize) -> Result<Vec<u8>, String> {
    let start = data.len().next_multiple_of(SECTOR_SIZE);
    let mut disk = data.to_vec();
    disk.resize(start + ROOM, 0);
    let mut machine = Machine::on(&Arc::new(disk));
    run(
        &mut machine,
        &[what, &data.len().to_string(), &part.to_string()],
        what,
    )?;
    let size: usize = machine.printed()[0].parse().unwrap();
    Ok(machine.data[start..start + size].to_vec())
}

/// More than any test's file takes, however it is compressed.
const ROOM: usize = 6 << 20;

/// Data of several kinds: none, little, all alike, random, text, code, and
/// some with repeats from as far back as they can be.
fn samples() -> Vec<Vec<u8>> {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut random =
        |size: usize, kinds: usize| (0..size).map(|_| rng.below(kinds) as u8).collect::<Vec<u8>>();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let text = std::fs::read(root.join("Cargo.lock")).unwrap();
    let wasm = std::fs::read(root.join("lang/parser/seed.wasm")).unwrap();
    let noise = random(40_000, 256);
    let far = [
        &noise[..32768],
        &noise[..300],
        &noise[7..32768],
        &noise[..32768 + 500],
        &noise[..900],
    ]
    .concat();
    vec![
        vec![],
        b"a".to_vec(),
        vec![0; 3 << 20],
        random(200_000, 256),
        random(200_000, 4),
        random(70_000, 60),
        far,
        text.clone(),
        wasm.clone(),
        [
            &wasm[..100_000],
            &noise,
            &text[..50_000],
            &vec![b' '; 300_000],
            &noise,
        ]
        .concat(),
    ]
}

#[test]
fn zlib_reads_what_the_library_makes() {
    let Some(judge) = Judge::find("deflate-write") else {
        return;
    };
    let samples = samples();
    let mut rng = Rng(7);
    let files: Vec<Vec<u8>> = samples
        .iter()
        .map(|data| library("compress", data, [100, 5000, 60_000][rng.below(3)]).unwrap())
        .collect();
    let wanted: Vec<String> = samples.into_iter().map(|data| said(&Ok(data))).collect();
    assert_eq!(judge.read("read", &files), wanted);
}

/// It finds about as many repeats as zlib does.
#[test]
fn files_are_about_as_small_as_those_of_zlib() {
    let Some(judge) = Judge::find("deflate-size") else {
        return;
    };
    for data in samples() {
        let size = library("compress", &data, 65536).unwrap().len();
        let zlib = judge.make(&data)[2].len();
        assert!(
            size <= zlib + zlib / 100 + 200,
            "{size} bytes, but {zlib} by zlib"
        );
    }
}

#[test]
fn the_library_reads_what_zlib_makes() {
    let Some(judge) = Judge::find("deflate-read") else {
        return;
    };
    let mut rng = Rng(9);
    for data in samples() {
        for (way, file) in judge.make(&data).iter().enumerate() {
            let part = [77, 3000, 65536][rng.below(3)];
            let out = library("read", file, part).unwrap();
            assert!(out == data, "way {way}: {} bytes of {}", out.len(), data.len());
        }
    }
}

/// Damaged files: the library never traps, and says that they are damaged
/// whenever zlib does. Both also read the compressed data alone, since gzip's
/// checksum would notice whatever else goes wrong.
#[test]
fn damaged_files_are_noticed() {
    let Some(judge) = Judge::find("deflate-damage") else {
        return;
    };
    let samples = samples();
    let mut files = judge.make(&samples[7][..20_000]);
    files.extend(judge.make(&samples[6][..3000]));
    files.extend(judge.make(b"a text, a text, and another text"));
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for what in ["read", "inflate"] {
        let damaged: Vec<Vec<u8>> = (0..RUNS)
            .map(|_| {
                let file = &files[rng.below(files.len())];
                damage(
                    if what == "read" {
                        file
                    } else {
                        &file[10..file.len() - 8]
                    },
                    &mut rng,
                )
            })
            .collect();
        let wanted = judge.read(what, &damaged);
        for (i, (file, wanted)) in damaged.iter().zip(&wanted).enumerate() {
            let got = said(&library(what, file, [1000, 65536][rng.below(2)]));
            assert_eq!(&got, wanted, "{what} {i}");
        }
        let noticed = wanted.iter().filter(|said| *said == "damaged").count();
        assert!(
            noticed > RUNS / 4 && noticed < RUNS,
            "{what}: {noticed} were damaged"
        );
    }
}

const RUNS: usize = 400;

/// `file` with one to three changes.
fn damage(file: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut file = file.to_vec();
    for _ in 0..1 + rng.below(3) {
        // Damage does the most where a block says what its codes are.
        let end = [30, 200, file.len()][rng.below(3)].min(file.len());
        let at = rng.below(end);
        match rng.below(8) {
            0 => file.truncate(at + 1),
            1 => file.extend(&[0, 0, 0x1f, 0x8b, 1][rng.below(4)..]),
            2 => file[at] = rng.below(256) as u8,
            _ => file[at] ^= 1 << rng.below(8),
        }
    }
    file
}
