//! What several tests use.

#![allow(dead_code)] // no test uses all of it

use std::io;
use std::sync::{Arc, Mutex};

use gzsql::disk::Disk;
use gzsql::engine::{Database, Output};
use gzsql::parser::parse;
use gzsql::users::Role;
use gzsql::value::Value;

/// A copy is the same disk.
#[derive(Clone, Default)]
pub struct MemoryDisk(Arc<Mutex<Vec<u8>>>);

impl MemoryDisk {
    pub fn with(bytes: &[u8]) -> MemoryDisk {
        MemoryDisk(Arc::new(Mutex::new(bytes.to_vec())))
    }
}

impl Disk for MemoryDisk {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.lock().unwrap().len() as u64)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let at = offset as usize;
        buf.copy_from_slice(&self.0.lock().unwrap()[at..at + buf.len()]);
        Ok(())
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let (at, mut bytes) = (offset as usize, self.0.lock().unwrap());
        let len = bytes.len().max(at + data.len());
        bytes.resize(len, 0);
        bytes[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.lock().unwrap().truncate(len as usize);
        Ok(())
    }
}

pub fn database(statements: &[&str]) -> Database {
    let mut db = Database::with_disk(Box::new(MemoryDisk::default()), 1000).unwrap();
    for sql in statements {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db
}

/// The result as text, one line per row.
pub fn query(db: &mut Database, sql: &str) -> Vec<String> {
    let statement = parse(sql).unwrap().unwrap();
    let described = db.describe(&statement, &[]).unwrap();
    let described = described.columns.unwrap();
    match db.execute(sql) {
        Ok(Output::Rows { rows, columns }) => rows
            .iter()
            .inspect(|row| {
                // What network clients are told in advance must be true.
                assert!(
                    columns.iter().eq(described.iter().map(|(name, _)| name)),
                    "{sql}"
                );
                for (value, (_, data_type)) in row.iter().zip(&described) {
                    assert!(value.data_type().is_none_or(|t| t == *data_type), "{sql}");
                }
            })
            .map(|row| {
                row.iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// Runs something that must fail, and gives the message.
pub fn error(db: &mut Database, sql: &str) -> String {
    match db.execute(sql) {
        Err(e) => e.to_string(),
        Ok(output) => panic!("{sql}: {output:?}"),
    }
}

/// A simple generator of random numbers below a limit.
pub fn random(mut seed: u64) -> impl FnMut(u64) -> u64 {
    move |limit| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % limit
    }
}

/// The role of a user who has logged in.
pub fn role(db: &Database, name: &str) -> Role {
    // What a connection gets once it is logged in is made by the server, so
    // look at the description instead.
    let text = format!("{:?}", db.users()[name]);
    let stamp = text.split("stamp: ").nth(1).unwrap();
    let stamp = stamp.split(',').next().unwrap().parse().unwrap();
    Role::User {
        name: name.into(),
        stamp,
    }
}
