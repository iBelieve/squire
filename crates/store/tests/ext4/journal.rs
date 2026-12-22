//! Journals that others left with changes to finish: the library has to do
//! what their transactions say, as `e2fsck` does. `debugfs` writes them, with
//! the features that Linux gives its journals.

use crate::common::{Judges, bytes, judges};
use crate::{Machine, Rng, damage, run};
use squire_store::SECTOR_SIZE;
use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;

const BLOCK: usize = 1024;

/// Blocks that nothing uses, on the disks here.
const FREE: usize = 24_000;

/// What two transactions do: the first names blocks that the ones before it
/// are not to change after all, and the second changes blocks. (debugfs loses
/// the end of one that does both.)
#[derive(Default)]
struct Transaction {
    blocks: BTreeMap<usize, Vec<u8>>,
    revoked: Vec<usize>,
}

/// Transactions picked at random, about the same few blocks.
fn transactions(rng: &mut Rng) -> Vec<Transaction> {
    let mut all = Vec::new();
    for i in 0..2 + rng.below(8) {
        let mut one = Transaction::default();
        // Some need several blocks of tags.
        let count = [3, 10, 150][rng.below(3)];
        for _ in 0..1 + rng.below(count) {
            let mut data = bytes(BLOCK, (i * 40 + rng.below(40)) as u8);
            if rng.below(4) == 0 {
                // What the journal's own blocks start with.
                data[..4].copy_from_slice(&[0xc0, 0x3b, 0x39, 0x98]);
            }
            one.blocks.insert(FREE + rng.below(200), data);
        }
        if rng.below(2) == 0 {
            one.revoked = (0..1 + rng.below(20)).map(|_| FREE + rng.below(200)).collect();
        }
        all.push(one);
    }
    all
}

/// What `disk` should be after `done`.
fn finished(disk: &[u8], done: &[Transaction]) -> Vec<u8> {
    let mut blocks = BTreeMap::new();
    for one in done {
        for block in &one.revoked {
            blocks.remove(block);
        }
        blocks.extend(&one.blocks);
    }
    let mut disk = disk.to_vec();
    for (block, data) in blocks {
        disk[block * BLOCK..(block + 1) * BLOCK].copy_from_slice(data);
    }
    disk
}

/// The bytes of the blocks that transactions change.
fn changed(disk: &[u8]) -> &[u8] {
    &disk[FREE * BLOCK..(FREE + 200) * BLOCK]
}

impl Judges {
    /// `disk` with `all` in its journal, which `open` opens.
    fn log(&self, disk: &[u8], open: &str, all: &[Transaction]) -> Arc<Vec<u8>> {
        let path = self.dir.join("logged.img");
        fs::write(&path, disk).unwrap();
        let mut commands = format!("{open}\n");
        let list = |blocks: &mut dyn Iterator<Item = usize>| {
            blocks.map(|b| b.to_string()).collect::<Vec<_>>().join(",")
        };
        for (i, one) in all.iter().enumerate() {
            let data = self.dir.join(format!("data-{i}"));
            fs::write(&data, one.blocks.values().flatten().copied().collect::<Vec<u8>>()).unwrap();
            if !one.revoked.is_empty() {
                let revoked = list(&mut one.revoked.iter().copied());
                commands += &format!("journal_write -r {revoked}\n");
            }
            let blocks = list(&mut one.blocks.keys().copied());
            commands += &format!("journal_write -b {blocks} {}\n", data.display());
        }
        commands += "journal_close\n";
        let script = self.dir.join("commands");
        fs::write(&script, commands).unwrap();
        let out = Command::new(&self.debugfs)
            .args(["-w", "-f"])
            .arg(&script)
            .arg(&path)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert_eq!(said.lines().count(), 1, "debugfs: {said}");
        Arc::new(fs::read(&path).unwrap())
    }

    /// Where on `disk` the first block of its journal is.
    fn journal(&self, disk: &[u8]) -> usize {
        // The journal starts with the only block that begins as one of a log
        // does.
        let start = [0xc0, 0x3b, 0x39, 0x98, 0, 0, 0, 4];
        disk.chunks(BLOCK).position(|b| b.starts_with(&start)).unwrap() * BLOCK
    }
}

/// How the journals are written, and on which disks: as Linux does, with
/// checksums in both or in neither.
const FORMS: [(&str, &str); 4] = [
    ("journal_open -c -v 3", "metadata_csum"),
    ("journal_open -c -v 3", "^64bit,metadata_csum"),
    ("journal_open", "^metadata_csum"),
    ("journal_open", "^64bit,^metadata_csum"),
];

#[test]
fn it_finishes_what_others_left() {
    let Some(judges) = judges("ext4-journal") else {
        return;
    };
    for seed in 0..24 {
        let (open, features) = FORMS[seed % FORMS.len()];
        let what = format!("{open} with {features}, seed {seed}");
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(seed as u64 + 1));
        let empty = judges.empty(&["-q", "-F", "-t", "ext4", "-b", "1024", "-O", features], 32);
        let all = transactions(&mut rng);
        let logged = judges.log(&empty, open, &all);
        let mut machine = Machine::on(&logged);
        assert_eq!(run(&mut machine, &["change"], &what), Ok(()), "{what}");
        judges.check(&machine.data, false, &what);
        let wanted = finished(&empty, &all);
        assert!(changed(&machine.data) == changed(&wanted), "{what}");
        // The journal is one to go on with.
        let changes = ["change", "file|/a", "write|/a|0|5000|1", "commit"];
        assert_eq!(run(&mut machine, &changes, &what), Ok(()), "{what}");
        judges.check(&machine.data, false, &what);
        // e2fsck does the same.
        judges.check(&logged, true, &what);
        assert!(
            changed(&judges.checked()) == changed(&wanted),
            "{what}, by e2fsck"
        );
    }
}

/// With checksums, a transaction whose end or list of blocks is damaged was
/// never whole, as far as anyone can tell, but blocks of a whole one that
/// are damaged must not go on the disk.
#[test]
fn it_notices_damage_in_a_journal() {
    let Some(judges) = judges("ext4-journal-damage") else {
        return;
    };
    let empty = judges.empty(&["-q", "-F", "-t", "ext4", "-b", "1024"], 32);
    let write = |seed: u8| Transaction {
        blocks: (0..3).map(|i| (FREE + i, bytes(BLOCK, seed + i as u8))).collect(),
        revoked: vec![],
    };
    let all = [write(1), write(11)];
    let logged = judges.log(&empty, FORMS[0].0, &all);
    let journal = judges.journal(&logged);
    // Each has a block of tags, three others and an end, from block 1 on.
    let after_damage = |block: usize, at: usize| {
        let mut disk = logged.to_vec();
        disk[journal + block * BLOCK + at] ^= 1;
        let mut machine = Machine::on(&Arc::new(disk));
        let result = run(&mut machine, &["change"], "a damaged journal");
        (result, machine)
    };
    let first = finished(&empty, &all[..1]);
    for (block, at) in [(6, 20), (10, 16), (10, 500)] {
        let (result, machine) = after_damage(block, at);
        assert_eq!(result, Ok(()));
        assert!(
            changed(&machine.data) == changed(&first),
            "byte {at} of block {block}"
        );
    }
    for (block, why) in [
        (8, "the file system's journal is damaged: let e2fsck repair it"),
        (0, "the file system's journal is damaged"),
    ] {
        let (result, machine) = after_damage(block, 200);
        assert_eq!(result, Err(why.into()));
        assert!(
            machine.log.is_empty(),
            "nothing is written to a disk that needs repair"
        );
    }
}

/// Whatever a damaged journal says, opening the disk gives an error or
/// finishes something, but never stops the program.
#[test]
fn damaged_journals_do_not_stop_it() {
    let Some(judges) = judges("ext4-journal-damaged") else {
        return;
    };
    for (i, (open, features)) in FORMS.into_iter().enumerate() {
        let empty = judges.empty(&["-q", "-F", "-t", "ext4", "-b", "1024", "-O", features], 32);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15u64.wrapping_mul(i as u64 + 100));
        let mut all = transactions(&mut rng);
        all.truncate(4);
        let logged = judges.log(&empty, open, &all);
        let start = judges.journal(&logged) / SECTOR_SIZE;
        // The journal's own blocks, and a few of others.
        let sectors: Vec<u64> = (start..start + 40 * BLOCK / SECTOR_SIZE)
            .filter(|s| s % 2 == 1 || logged[s * SECTOR_SIZE..].starts_with(&[0xc0, 0x3b, 0x39, 0x98]))
            .map(|s| s as u64)
            .collect();
        for round in 0..60 {
            let mut disk = logged.to_vec();
            damage(&mut disk, &sectors, &mut rng);
            let what = format!("{open} with {features}, damage {round}");
            let _ = run(&mut Machine::on(&Arc::new(disk)), &["change"], &what);
        }
    }
}
