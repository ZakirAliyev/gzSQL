//! Writes all data anew, page after page without gaps: into another file for
//! BACKUP, and to the front of the same file for VACUUM.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::btree::{self, Builder, Cursor};
use crate::catalog::Catalog;
use crate::codec::{encode_table, encode_user, encode_view};
use crate::disk::{FileDisk, check_has_files};
use crate::error::{Error, Result};
use crate::pager::{NONE, PageId, Pager, State};

/// What a copy keeps in memory: 4 MB of pages.
const COPY_PAGES: usize = 1024;

/// Writes a copy of the database to a new file. It appears there only when it
/// is complete and would survive a power cut.
pub fn back_up(from: &mut Pager, catalog: &Catalog, path: &Path) -> Result<()> {
    check_has_files()?;
    check_is_new(path)?;
    let unfinished = Unfinished::beside(path);
    let mut to = Pager::open(Box::new(FileDisk::create(&unfinished.0)?), COPY_PAGES)?;
    let mut catalog = catalog.clone();
    let entries = move_tables(&mut catalog, &mut |root| {
        let mut builder = Builder::default();
        let mut cursor = Cursor::seek(from, root, &[])?;
        while let Some((key, value)) = cursor.next(from)? {
            builder.add(&mut to, &key, &value)?;
        }
        builder.finish(&mut to)
    })?;
    let root = build_catalog(&mut to, &entries)?;
    to.commit_state(State {
        catalog_root: root,
        history_root: NONE, // only the current version is copied
        ..from.state()
    })?;
    to.sync()?;
    drop(to); // closes the file
    check_is_new(path)?;
    fs::rename(&unfinished.0, path)?;
    sync_directory(path)?;
    Ok(())
}

/// A copy that is not complete. It has another name, so that nobody can take
/// it for a good one, and is deleted if the work fails.
struct Unfinished(PathBuf);

impl Unfinished {
    fn beside(path: &Path) -> Unfinished {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{}-{n}.part", std::process::id()));
        Unfinished(name.into())
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        // After success there is no such file any more.
        let _ = fs::remove_file(&self.0);
    }
}

fn check_is_new(path: &Path) -> Result<()> {
    // Also true for a link that leads nowhere.
    if path.symlink_metadata().is_ok() {
        let path = path.display();
        return Err(Error::Query(format!("there is already a file \"{path}\"")));
    }
    Ok(())
}

/// Makes the new name of a file survive a power cut.
#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    let directory = path.parent().filter(|d| !d.as_os_str().is_empty());
    fs::File::open(directory.unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}

/// Windows cannot do this for a directory.
#[cfg(not(unix))]
fn sync_directory(_: &Path) -> Result<()> {
    Ok(())
}

/// Writes all trees to other places in the same file and gives the new root of
/// the catalog. The caller commits or undoes it.
pub fn rebuild(pager: &mut Pager, catalog: &mut Catalog, old_root: PageId) -> Result<PageId> {
    let entries = move_tables(catalog, &mut |root| {
        let mut builder = Builder::default();
        let mut cursor = Cursor::seek(pager, root, &[])?;
        while let Some((key, value)) = cursor.next(pager)? {
            builder.add(pager, &key, &value)?;
        }
        btree::clear(pager, root)?;
        builder.finish(pager)
    })?;
    btree::clear(pager, old_root)?;
    build_catalog(pager, &entries)
}

/// Moves each tree with `move_tree`, which gives its new root. Returns the new
/// entries of the catalog.
fn move_tables(
    catalog: &mut Catalog,
    move_tree: &mut dyn FnMut(PageId) -> Result<PageId>,
) -> Result<BTreeMap<u64, Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for (name, table) in &mut catalog.tables {
        let table = Arc::make_mut(table);
        table.root = move_tree(table.root)?;
        for index in &mut table.indexes {
            index.root = move_tree(index.root)?;
        }
        entries.insert(table.id, encode_table(name, table));
    }
    let views = catalog.views.iter();
    entries.extend(views.map(|(name, view)| (view.id, encode_view(name, view))));
    let users = catalog.users.iter();
    entries.extend(users.map(|(name, user)| (user.id, encode_user(name, user))));
    Ok(entries)
}

fn build_catalog(pager: &mut Pager, entries: &BTreeMap<u64, Vec<u8>>) -> Result<PageId> {
    let mut builder = Builder::default();
    for (id, entry) in entries {
        builder.add(pager, &id.to_be_bytes(), entry)?;
    }
    builder.finish(pager)
}
