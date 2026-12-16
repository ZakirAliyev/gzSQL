//! Old versions of the database, for `AS OF`.
//!
//! As a saved page is never changed in place, an old version is there as long as
//! its pages are not used again. The history is a tree with an entry for each old
//! version:
//!
//! ```text
//! key    time when it was saved | number, both so that bytes sort like numbers
//! value  root of its catalog (u32) | pages that the next version gave up (u32 each)
//! ```
//!
//! These pages are needed by this version and perhaps by earlier ones. So if
//! always the oldest version is dropped, they become free with it. The current
//! version is not in the tree but in the header.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::btree::{self, Cursor};
use crate::catalog::Catalog;
use crate::datetime;
use crate::error::{Error, Result};
use crate::pager::{NONE, PAGE_SIZE, PageId, Pager, State, Version, get_u32};
use crate::value::Value;

pub const FOREVER: i64 = i64::MAX;

const MICROS: [(i64, &str); 4] = [
    (86_400_000_000, "day"),
    (3_600_000_000, "hour"),
    (60_000_000, "minute"),
    (1_000_000, "second"),
];

/// Commits what has changed, and keeps the version before it if wanted. After an
/// error the caller must call `rollback`.
pub fn commit(pager: &mut Pager, catalog_root: PageId, last_id: u64) -> Result<()> {
    let old = pager.state();
    let now = datetime::now();
    let mut new = State {
        catalog_root,
        last_id,
        // Versions stay in order even if the clock is set back.
        time: now.max(old.time),
        ..old
    };
    if old.keep > 0 {
        let given_up = pager.take_given_up();
        let mut value = old.catalog_root.to_le_bytes().to_vec();
        value.extend(given_up.iter().flat_map(|id| id.to_le_bytes()));
        let key = key(old.time, pager.commit_number());
        btree::insert(pager, &mut new.history_root, &key, &value)?;
        drop_old(pager, &mut new, now)?;
    }
    pager.commit_state(new)
}

/// Sets how long old versions are kept, from now on.
pub fn set_keep(pager: &mut Pager, keep: i64) -> Result<()> {
    let mut state = pager.state();
    let now = datetime::now();
    state.keep = keep;
    if state.time == 0 {
        state.time = now;
    }
    if keep > 0 {
        drop_old(pager, &mut state, now)?;
    } else {
        let mut cursor = Cursor::seek(pager, state.history_root, &[])?;
        while let Some((_, value)) = cursor.next(pager)? {
            pager.free_after_commit(pages(&value));
        }
        btree::clear(pager, state.history_root)?;
        state.history_root = NONE;
    }
    pager.commit_state(state)
}

/// Drops the versions that were replaced longer ago than `keep`.
fn drop_old(pager: &mut Pager, state: &mut State, now: i64) -> Result<()> {
    let end = now.saturating_sub(state.keep);
    loop {
        let mut cursor = Cursor::seek(pager, state.history_root, &[])?;
        let Some((oldest, value)) = cursor.next(pager)? else {
            return Ok(());
        };
        let next = cursor.next_with(pager, |key, _| time_of(key))?;
        if state.keep == FOREVER || next.unwrap_or(state.time) > end {
            return Ok(());
        }
        pager.free_after_commit(pages(&value));
        btree::delete(pager, &mut state.history_root, &oldest)?;
    }
}

fn key(time: i64, commit: u64) -> [u8; 16] {
    let mut key = [0; 16];
    key[..8].copy_from_slice(&(time ^ i64::MIN).to_be_bytes());
    key[8..].copy_from_slice(&commit.to_be_bytes());
    key
}

fn time_of(key: &[u8]) -> Result<i64> {
    let time = key.first_chunk().copied().ok_or_else(bad_entry)?;
    Ok(i64::from_be_bytes(time) ^ i64::MIN)
}

fn root_of(value: &[u8]) -> Result<PageId> {
    if value.len() < 4 || !value.len().is_multiple_of(4) {
        return Err(bad_entry());
    }
    Ok(get_u32(value, 0))
}

fn pages(value: &[u8]) -> impl Iterator<Item = PageId> {
    let (parts, _) = value.as_chunks::<4>();
    parts.iter().skip(1).map(|id| u32::from_le_bytes(*id))
}

fn bad_entry() -> Error {
    Error::Corrupt("bad entry in the history".into())
}

/// The tables, views and users as they were at some time. `version` must stay
/// until nothing of them is read any more. Also gives the root, which tells
/// versions apart.
pub fn catalog_at(version: &Arc<Version>, time: i64) -> Result<(PageId, Catalog)> {
    let pager = &mut version.reader(Arc::new(AtomicBool::new(false)));
    let state = pager.state();
    let root = if time >= state.time && state.time != 0 {
        state.catalog_root
    } else {
        let end = key(time, u64::MAX);
        let mut cursor = Cursor::seek(pager, state.history_root, &end)?;
        let Some(key) = cursor.previous(pager)? else {
            return Err(too_early(pager));
        };
        let root = btree::get_with(pager, state.history_root, &key, root_of)?;
        root.ok_or_else(bad_entry)?
    };
    Ok((root, Catalog::load(pager, root)?))
}

fn too_early(pager: &mut Pager) -> Error {
    if pager.state().keep == 0 {
        return Error::Query(
            "AS OF: old data is not kept in this database; KEEP HISTORY FOR 7 DAYS begins with it"
                .into(),
        );
    }
    match begin(pager) {
        Ok(begin) => Error::Query(format!(
            "AS OF: the history begins at {}",
            datetime::show_timestamp(begin)
        )),
        Err(e) => e,
    }
}

/// The time of the oldest version.
fn begin(pager: &mut Pager) -> Result<i64> {
    let state = pager.state();
    let mut cursor = Cursor::seek(pager, state.history_root, &[])?;
    let oldest = cursor.next_with(pager, |key, _| time_of(key))?;
    Ok(oldest.unwrap_or(state.time))
}

/// The row of SHOW HISTORY.
pub fn show(pager: &mut Pager) -> Result<Vec<Value>> {
    let state = pager.state();
    let (mut versions, mut old_pages) = (0, 0);
    let mut cursor = Cursor::seek(pager, state.history_root, &[])?;
    while let Some(count) = cursor.next_with(pager, |_, value| Ok(pages(value).count()))? {
        versions += 1;
        old_pages += count;
    }
    let since = match state.keep {
        0 => Value::Null,
        _ => Value::Timestamp(begin(pager)?),
    };
    Ok(vec![
        Value::Text(show_keep(state.keep)),
        since,
        Value::Int(versions),
        Value::Int((old_pages * PAGE_SIZE) as i64),
    ])
}

fn show_keep(keep: i64) -> String {
    let mut units = MICROS.iter();
    match units.find(|(micros, _)| keep % micros == 0) {
        _ if keep == 0 => "nothing".into(),
        Some((micros, unit)) if keep != FOREVER => {
            let n = keep / micros;
            format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
        }
        _ => "everything".into(),
    }
}

/// Checks that all old versions can be read, and that just those pages are kept
/// that they need. Adds the pages of the history to `used`, which has those of
/// the current version.
pub fn check(pager: &mut Pager, used: &mut Vec<PageId>) -> Result<()> {
    #[derive(Clone, Copy, PartialEq)]
    enum Page {
        Unknown,
        Kept,
        Seen,
    }
    let mut known: Vec<Page> = Vec::new();
    let mut mark = |id: PageId, new: Page| {
        let id = id as usize;
        if id >= known.len() {
            known.resize(id + 1, Page::Unknown);
        }
        std::mem::replace(&mut known[id], new)
    };
    for id in &*used {
        mark(*id, Page::Seen);
    }
    let root = pager.state().history_root;
    let mut roots = Vec::new();
    let mut kept = Vec::new();
    let mut cursor = Cursor::seek(pager, root, &[])?;
    while let Some((_, value)) = cursor.next(pager)? {
        roots.push(root_of(&value)?);
        kept.extend(pages(&value));
    }
    for id in &kept {
        mark(*id, Page::Kept);
    }
    for root in roots {
        let mut visit = |id| match mark(id, Page::Seen) {
            Page::Kept => Ok(true),
            // What is below it has been seen too.
            Page::Seen => Ok(false),
            Page::Unknown => Err(Error::Corrupt(format!(
                "page {id} of an old version is not kept"
            ))),
        };
        btree::visit_pages(pager, root, &mut visit)?;
        for root in Catalog::load(pager, root)?.roots() {
            btree::visit_pages(pager, root, &mut visit)?;
        }
    }
    if let Some(id) = kept.iter().find(|id| mark(**id, Page::Seen) == Page::Kept) {
        return Err(Error::Corrupt(format!("page {id} is kept for nothing")));
    }
    used.extend(kept);
    btree::visit_pages(pager, root, &mut |id| {
        used.push(id);
        Ok(true)
    })
}
