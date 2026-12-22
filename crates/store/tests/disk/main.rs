//! `lib/disk`, the library written in Squire that reads partition tables, on
//! tables made by `sfdisk`: it has to find what they say, and give errors,
//! never trap, for damaged ones.

#[path = "../common/mod.rs"]
mod common;
#[path = "../common/machine.rs"]
mod machine;

use common::tools;
use machine::{Machine, Rng, damage, read, run};
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;

/// The app that uses the library.
const PROGRAM: &str = "tests/disk/program";

const DISK_SIZE: usize = 8 << 20;

/// A disk with the partition table that `sfdisk` makes of `script`. Each
/// sector outside of it starts with its number.
fn disk(test: &str, script: &str) -> Option<Vec<u8>> {
    let ([sfdisk], dir) = tools(test, "fdisk", ["sfdisk"])?;
    let path = dir.join("disk.img");
    let numbered = |disk: &mut Vec<u8>, from: usize, to: usize| {
        for sector in from..to {
            disk[sector * 512] = sector as u8;
        }
    };
    fs::write(&path, vec![0; DISK_SIZE]).unwrap();
    let mut child = Command::new(sfdisk)
        .arg("-q")
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success(), "sfdisk {script}");
    let mut disk = fs::read(&path).unwrap();
    numbered(&mut disk, 64, DISK_SIZE / 512 - 64);
    Some(disk)
}

const MBR: &str = "label: dos\n\
    2048,4096,c,*\n\
    8192,2048,83\n";

const GPT: &str = "label: gpt\n\
    start=2048,size=4096,type=U,name=\"boot ☃\"\n\
    size=2048,start=10240,type=C4B8200C-20DC-4DB0-95A6-5F16762073E8\n\
    size=1024,start=8192,type=L,name=\"a name of 36 characters, and no more\"\n";

fn list(disk: Vec<u8>) -> Result<Vec<String>, String> {
    let (lines, result) = read(&Arc::new(disk), &["list"], "list");
    result.map(|()| lines)
}

#[test]
fn it_finds_the_partitions() {
    let Some(mbr) = disk("disk-mbr", MBR) else { return };
    assert_eq!(
        list(mbr).unwrap(),
        ["1 2048 4096 c ".to_string(), "2 8192 2048 83 ".into()]
    );
    let gpt = disk("disk-gpt", GPT).unwrap();
    let found = [
        "1 2048 4096 c12a7328-f81f-11d2-ba4b-00a0c93ec93b boot ☃",
        "2 10240 2048 Squire ",
        "3 8192 1024 0fc63daf-8483-4772-8e79-3d69d8477de4 a name of 36 characters, and no more",
    ];
    assert_eq!(list(gpt.clone()).unwrap(), found);
    // An image written to a larger disk: its second table is not at the end.
    let mut larger = gpt;
    larger.resize(DISK_SIZE * 2, 0);
    assert_eq!(list(larger).unwrap(), found);
    assert_eq!(list(disk("disk-gpt", "label: gpt\n").unwrap()).unwrap().len(), 0);
}

/// What has a partition cannot reach outside of it.
#[test]
fn a_part_is_only_its_partition() {
    let Some(gpt) = disk("disk-part", GPT) else { return };
    let gpt = Arc::new(gpt);
    let part = |args: &[&str]| read(&gpt, args, "part");
    let first = 10240u32 as u8;
    assert_eq!(
        part(&["read", "2", "0", "2"]).0,
        [format!("2048 {first} {}", first + 1)]
    );
    assert_eq!(part(&["read", "2", "2047", "1"]).0, ["2048 255"]);
    assert_eq!(part(&["read", "4", "0", "1"]).1, Err("no partition 4".into()));

    for (command, sector, count) in [
        ("read", "2047", "2"),
        ("read", "-1", "1"),
        ("write", "2047", "2"),
        ("write", "-1", "1"),
        ("write", "2048", "1"),
    ] {
        let mut machine = Machine::on(&gpt);
        let result = run(&mut machine, &[command, "2", sector, count], "outside");
        let why = format!("the partition does not have {count} sectors from sector {sector}");
        assert_eq!(result, Err(why));
        assert!(machine.log.is_empty());
    }

    let mut machine = Machine::on(&gpt);
    assert_eq!(run(&mut machine, &["write", "2", "2046", "2"], "write"), Ok(()));
    let mut wanted = gpt.to_vec();
    wanted[(10240 + 2046) * 512..(10240 + 2048) * 512].fill(b'!');
    assert!(*machine.data == wanted);
}

#[test]
fn it_refuses_what_makes_no_sense() {
    let Some(gpt) = disk("disk-refuse", GPT) else {
        return;
    };
    let mbr = disk("disk-refuse", MBR).unwrap();
    let refuse = |disk: &[u8], why: &str, change: &dyn Fn(&mut Vec<u8>)| {
        let mut disk = disk.to_vec();
        change(&mut disk);
        assert_eq!(list(disk), Err(why.to_string()));
    };
    refuse(&gpt, "the disk is empty", &|d| d.clear());
    refuse(&gpt, "the disk has no partition table", &|d| d.fill(0));
    // Code, as in the first sector of a file system.
    refuse(&mbr, "the disk has no partition table", &|d| d[446] = 0x74);
    let damaged = "the disk's partition table is damaged";
    refuse(
        &mbr,
        &format!("{damaged}: partition 2 is not on the disk"),
        &|d| d[446 + 16 + 11] = 0xff,
    );
    refuse(&mbr, &format!("{damaged}: its partitions overlap"), &|d| {
        d[446 + 13] = 0x20
    });
    // The header, its checksum and an entry's name.
    for at in [512, 512 + 16, 1024 + 60] {
        refuse(&gpt, damaged, &|d| d[at] ^= 1);
    }
    refuse(&gpt, damaged, &|d| d.truncate(DISK_SIZE / 2));
    refuse(&gpt, damaged, &|d| d.truncate(1024));
}

/// A disk that is one file system, without partitions.
#[test]
fn it_finds_no_table_on_a_disk_without_one() {
    let Some(([fat, copy], dir)) = tools("disk-none", "dosfstools and mtools", ["mkfs.fat", "mformat"])
    else {
        return;
    };
    let path = dir.join("disk.img");
    let mut make = Command::new(fat);
    let mut format = Command::new(copy);
    format.args(["-T", "16384", "-h", "16", "-s", "63", "-i"]);
    for (command, after) in [(&mut make, None), (&mut format, Some("::"))] {
        fs::write(&path, vec![0; DISK_SIZE]).unwrap();
        assert!(command.arg(&path).args(after).status().unwrap().success());
        let why = Err("the disk has no partition table".to_string());
        assert_eq!(list(fs::read(&path).unwrap()), why);
    }
}

/// Damaged tables, with checksums that are right again: they give errors or
/// wrong partitions, but never trap or a partition outside the disk.
#[test]
fn damaged_tables_do_not_stop_it() {
    let Some(gpt) = disk("disk-damage", GPT) else {
        return;
    };
    let mbr = disk("disk-damage", MBR).unwrap();
    let mut noticed = 0;
    for seed in 0..RUNS {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed + 1));
        let mut disk = if seed % 4 == 0 { mbr.clone() } else { gpt.clone() };
        if seed % 4 == 0 {
            damage(&mut disk, &[0], &mut rng);
        } else {
            damage(&mut disk, &[1, 2, 2], &mut rng);
            let crc = crc32(&disk[1024..1024 + 128 * 128]);
            disk[512 + 88..512 + 92].copy_from_slice(&crc.to_le_bytes());
            disk[512 + 12..512 + 16].copy_from_slice(&92u32.to_le_bytes());
            disk[512 + 16..512 + 20].fill(0);
            let crc = crc32(&disk[512..512 + 92]);
            disk[512 + 16..512 + 20].copy_from_slice(&crc.to_le_bytes());
        }
        match list(disk) {
            Err(_) => noticed += 1,
            Ok(lines) => {
                for line in lines {
                    let mut words = line.split(' ').skip(1).map(|word| word.parse::<usize>());
                    let (start, count) = (words.next().unwrap(), words.next().unwrap());
                    assert!(start.unwrap() + count.unwrap() <= DISK_SIZE / 512, "{line}");
                }
            }
        }
    }
    assert!(noticed > RUNS / 4, "the damage was hardly noticed: {noticed}");
}

const RUNS: u64 = 400;

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |sum, &byte| {
        (0..8).fold(sum ^ u32::from(byte), |sum, _| {
            sum >> 1 ^ if sum & 1 == 1 { 0xedb8_8320 } else { 0 }
        })
    })
}
