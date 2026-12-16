//! Files of other versions. What is promised about them is in `docs/FORMAT.md`.

mod common;

use common::{MemoryDisk, error, query};
use gzsql::disk::Disk;
use gzsql::engine::Database;
use gzsql::error::Error;

const PAGE: usize = 4096;

fn open(disk: &MemoryDisk) -> Result<Database, Error> {
    Database::with_disk(Box::new(disk.clone()), 100)
}

fn bytes(disk: &MemoryDisk) -> Vec<u8> {
    let mut bytes = vec![0; disk.len().unwrap() as usize];
    disk.read_at(0, &mut bytes).unwrap();
    bytes
}

/// The slow way, to not trust the one under test.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(u32::MAX, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            crc >> 1 ^ (0xEDB8_8320 * (crc & 1))
        })
    })
}

/// Files made by the programs of these versions.
const FILES: [(&str, &[u8]); 8] = [
    ("0.6", include_bytes!("files/version-0.6.gzsql")),
    ("0.7", include_bytes!("files/version-0.7.gzsql")),
    ("0.8", include_bytes!("files/version-0.8.gzsql")),
    ("0.9", include_bytes!("files/version-0.9.gzsql")),
    ("0.10", include_bytes!("files/version-0.10.gzsql")),
    ("0.12", include_bytes!("files/version-0.12.gzsql")),
    ("0.13", include_bytes!("files/version-0.13.gzsql")),
    ("1.0", include_bytes!("files/version-1.0.gzsql")),
];

#[test]
fn opens_files_of_all_versions() {
    for (version, file) in FILES {
        let disk = MemoryDisk::with(file);
        let mut db = open(&disk).unwrap();
        db.check().unwrap();
        let tables: Vec<String> = db.tables().keys().cloned().collect();
        assert!(!tables.is_empty());
        let read = |db: &mut Database| -> Vec<_> {
            let all = tables.iter().map(|t| format!("SELECT * FROM \"{t}\""));
            all.map(|sql| query(db, &sql)).collect()
        };
        let before = read(&mut db);
        drop(db);
        assert!(bytes(&disk) == file, "{version} was changed by reading");

        // The first change brings it to the newest format.
        let mut db = open(&disk).unwrap();
        db.execute("CREATE TABLE something_new (a INT)").unwrap();
        drop(db);
        assert!(bytes(&disk).starts_with(b"GZSQL004"), "{version}");
        let mut db = open(&disk).unwrap();
        db.check().unwrap();
        assert_eq!(read(&mut db), before, "{version}");
    }
}

const PEOPLE: [&str; 3] = [
    "1 Aysel Bakı 10.25 1999-12-31 2026-12-16 10:30:15.5 0.5 true {\"a\":[1,null]} \\x00ff",
    "2 Orxan Gəncə -3.00 NULL NULL -1e300 false NULL NULL",
    "3 Nigar NULL 1.50 NULL NULL NULL NULL NULL NULL",
];

#[test]
fn every_kind_of_data_is_still_there() {
    let file = MemoryDisk::with(FILES[5].1);
    let mut db = open(&file).unwrap();
    assert_eq!(query(&mut db, "SELECT * FROM people ORDER BY id"), PEOPLE);
    assert_eq!(query(&mut db, "SELECT * FROM rich"), ["Aysel 10.25"]);
    let sql = "SELECT id FROM people WHERE city = 'Gəncə' AND total < 0";
    assert_eq!(query(&mut db, sql), ["2"]);
    assert_eq!(db.users().len(), 2);
    error(&mut db, "INSERT INTO people (id, name) VALUES (3, 'x')");
    error(&mut db, "INSERT INTO people (name, city) VALUES ('x', 'x')");
    db.execute("DELETE FROM cities WHERE name = 'Bakı'")
        .unwrap();
    db.execute("INSERT INTO people (name) VALUES ('x')")
        .unwrap();
    let sql = "SELECT id, total FROM people WHERE city IS NULL ORDER BY id";
    assert_eq!(query(&mut db, sql), ["1 10.25", "3 1.50", "4 1.50"]);
    db.check().unwrap();
}

#[test]
fn the_history_is_still_there() {
    // The programs deleted row 2 a second after these times.
    for (file, time) in [(6, "2026-12-16 08:53:14.9"), (7, "2026-12-16 09:03:10")] {
        let mut db = open(&MemoryDisk::with(FILES[file].1)).unwrap();
        let then = format!("SELECT * FROM people AS OF '{time}' ORDER BY id");
        for _ in 0..2 {
            let now = query(&mut db, "SELECT * FROM people ORDER BY id");
            assert_eq!(now, [PEOPLE[0], PEOPLE[2]]);
            assert_eq!(query(&mut db, &then), PEOPLE);
            db.execute("UPDATE cities SET name = name").unwrap();
            db.check().unwrap();
        }
    }
}

#[test]
fn the_header_is_as_described() {
    let disk = MemoryDisk::default();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE t (a INT)").unwrap();
    drop(db);
    let file = bytes(&disk);
    assert!(file[..PAGE] == file[PAGE..2 * PAGE]);
    let crc = u32::from_le_bytes(file[PAGE - 4..PAGE].try_into().unwrap());
    assert_eq!(crc, crc32(&file[..PAGE - 4]));
    assert_eq!(&file[..8], b"GZSQL004");
    assert_eq!(file[16..20], ((file.len() / PAGE) as u32).to_le_bytes());
    assert!(file[56..PAGE - 4].iter().all(|b| *b == 0));
}

#[test]
fn files_of_later_versions_are_refused_and_not_touched() {
    let disk = MemoryDisk::default();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE t (a INT)").unwrap();
    drop(db);
    let good = bytes(&disk);
    // Another format, and something new in this one.
    for (at, byte) in [(7, b'5'), (56, 1), (63, 128)] {
        // After a crash, one copy may still be that of an older program.
        for copies in [&[0, 1][..], &[0], &[1]] {
            let mut file = good.clone();
            for copy in copies {
                let header = &mut file[copy * PAGE..][..PAGE];
                header[at] = byte;
                let crc = crc32(&header[..PAGE - 4]);
                header[PAGE - 4..].copy_from_slice(&crc.to_le_bytes());
            }
            let disk = MemoryDisk::with(&file);
            match open(&disk) {
                Err(Error::Query(e)) => assert!(e.contains("newer version"), "{e}"),
                other => panic!("{at} {copies:?}: {:?}", other.err()),
            }
            assert!(bytes(&disk) == file);
        }
        // Without the right checksum it is only damage, and the other copy helps.
        let mut file = good.clone();
        file[at] = byte;
        let disk = MemoryDisk::with(&file);
        open(&disk).unwrap().check().unwrap();
        assert!(bytes(&disk) == good);
    }
}
