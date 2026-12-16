//! Splits the file into 4 KB pages, keeps recently used ones in memory, and
//! makes each group of changes (a transaction) happen completely or not at all.
//! Inside a transaction, a failed statement can be undone on its own.
//!
//! A saved page is never changed in place. A changed page is written to a free
//! place ("copy on write"), and only then does the header switch to the new
//! version. A crash before the switch leaves the old version untouched. For the
//! same reason other threads can go on reading a saved version (a `Version`)
//! while this one makes the next: its pages are not used again until the last
//! reader is done.
//!
//! ```text
//! page 0, 1  two copies of the header: magic, commit number, page count,
//!            catalog root, first free-list page, root of the history, time,
//!            how long to keep history, last number in the catalog, what a
//!            program must know to use the file, CRC
//! page 2..   CRC (u32) | kind (u8) | unused (u8) | count (u16) | content
//! ```
//!
//! All numbers are little-endian. The CRC also covers the page number, so a
//! page that landed in the wrong place is noticed too.
//!
//! `docs/FORMAT.md` describes the whole file. Every later version must read it.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::cache::Cache;
use crate::disk::Disk;
use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
pub type Page = [u8; PAGE_SIZE];

/// Position of a page in the file. 0 is the header, so it can mean "none".
pub type PageId = u32;
pub const NONE: PageId = 0;
const FIRST_PAGE: PageId = 2;

pub const KIND_LEAF: u8 = 1;
pub const KIND_INNER: u8 = 2;
pub const KIND_OVERFLOW: u8 = 3;
const KIND_FREE_LIST: u8 = 4;

const MAGIC: &[u8; 8] = b"GZSQL004";
/// Version 0.13.
const MAGIC_3: &[u8; 8] = b"GZSQL003";
/// Up to version 0.12. The header ended after the free list.
const MAGIC_2: &[u8; 8] = b"GZSQL002";
const OLD_MAGIC: &[u8; 8] = b"GZSQL001";
/// What all formats begin with, also later ones.
const MAGIC_START: &[u8] = b"GZSQL";
/// A u64 with one bit for each thing in the file that came after version 1.0
/// and that older programs would misunderstand. There is none yet.
const NEEDS_AT: usize = 56;
/// The CRC of everything before it. It stays here in all later formats.
const HEADER_CRC_AT: usize = PAGE_SIZE - 4;
const HEADER_CRC_AT_3: usize = 56;
const HEADER_CRC_AT_2: usize = 28;

/// A free-list page holds the next page's number at 8, then free page numbers.
const FREE_IDS_AT: usize = 12;
const FREE_IDS_PER_PAGE: usize = (PAGE_SIZE - FREE_IDS_AT) / 4;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Header {
    commit: u64,
    page_count: u32,
    free_list: PageId,
    state: State,
}

/// What a commit saves in the header for the layers above.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct State {
    pub catalog_root: PageId,
    /// See `history`.
    pub history_root: PageId,
    /// Since when the data is as it is, or 0 if that is not known.
    pub time: i64,
    /// For how many microseconds old versions are kept.
    pub keep: i64,
    /// The largest number that a table, view or user has had.
    pub last_id: u64,
}

const EMPTY: Header = Header {
    commit: 0,
    page_count: FIRST_PAGE,
    free_list: NONE,
    state: State {
        catalog_root: NONE,
        history_root: NONE,
        time: 0,
        keep: 0,
        last_id: 0,
    },
};

/// The file and the pages of it in memory, shared by all threads.
struct Store {
    disk: Box<dyn Disk>,
    cache: Cache,
    /// How many `Version`s there are of each commit.
    versions: Mutex<BTreeMap<u64, usize>>,
    /// How many bytes of rows a sort may keep in memory.
    sort_memory: AtomicUsize,
}

const SORT_MEMORY: usize = 64 << 20;

impl Store {
    fn versions(&self) -> MutexGuard<'_, BTreeMap<u64, usize>> {
        // Nothing can panic halfway through a change.
        self.versions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, id: PageId, page: &Arc<Page>) -> Result<()> {
        write_page(&*self.disk, id, page)?;
        self.cache.put(id, page.clone());
        Ok(())
    }
}

/// The database as it was after some commit. Its pages stay until it is
/// dropped.
pub struct Version {
    store: Arc<Store>,
    header: Header,
}

impl Version {
    /// A pager that can only read. Setting `cancelled` stops it.
    pub fn reader(self: &Arc<Version>, cancelled: Arc<AtomicBool>) -> Pager {
        let mut pager = Pager::new(self.store.clone(), RECENT_PAGES, 0);
        pager.header = self.header;
        pager.page_count = self.header.page_count;
        pager.cancelled = cancelled;
        pager.version = Some(self.clone());
        pager
    }

    /// Grows with every commit.
    pub fn number(&self) -> u64 {
        self.header.commit
    }
}

impl Drop for Version {
    fn drop(&mut self) {
        let mut versions = self.store.versions();
        if let Some(count) = versions.get_mut(&self.header.commit) {
            *count -= 1;
            if *count == 0 {
                versions.remove(&self.header.commit);
            }
        }
    }
}

/// How many pages a pager keeps at hand for itself, without any lock.
const RECENT_PAGES: usize = 256;

/// A page that is not written to the file yet.
struct Unsaved {
    page: Arc<Page>,
    /// Changed since the evictor last passed by.
    used: bool,
}

pub struct Pager {
    store: Arc<Store>,
    /// New pages do not go before this one. See `start_moving`.
    floor: PageId,
    /// Where the open commit cuts the file. All pages from here to the old end
    /// were free.
    cut: Option<PageId>,

    /// Set if it only reads this version.
    version: Option<Arc<Version>>,
    /// The last committed state.
    header: Header,
    page_count: u32,

    /// Pages that may be overwritten now.
    free: Vec<PageId>,
    /// Pages the last commit still needs; free once the next one succeeds.
    freed: Vec<PageId>,
    /// Pages freed by earlier commits, with the number of the commit. Versions
    /// before it may still need them.
    kept: VecDeque<(u64, Vec<PageId>)>,
    /// Pages allocated by this statement; these may be changed in place.
    fresh: HashSet<PageId>,
    /// Pages allocated by earlier statements of this transaction. They are
    /// copied like saved ones, so that a failed statement can be undone.
    earlier: HashSet<PageId>,
    /// Pages this statement gave up; still needed if it fails.
    released: Vec<PageId>,
    /// Pages that hold the committed free list itself.
    free_list_pages: Vec<PageId>,

    unsaved: HashMap<PageId, Unsaved>,
    /// Eviction order; holds every key of `unsaved`.
    queue: VecDeque<PageId>,
    max_unsaved: usize,
    /// The newest content of some pages; page `id` can only be at one place.
    recent: Vec<Option<(PageId, Arc<Page>)>>,
    pages_read: u64,

    /// Set from another thread to stop the running statement.
    cancelled: Arc<AtomicBool>,
    /// Set when a commit failed halfway, so what is on disk is unknown.
    broken: bool,
}

impl Pager {
    /// Keeps up to `cache_pages` pages in memory, and as many again of those
    /// that are changed but not saved.
    pub fn open(disk: Box<dyn Disk>, cache_pages: usize) -> Result<Pager> {
        let store = Store {
            disk,
            cache: Cache::new(cache_pages),
            versions: Mutex::default(),
            sort_memory: AtomicUsize::new(SORT_MEMORY),
        };
        let recent = RECENT_PAGES.min(cache_pages.max(1));
        let mut pager = Pager::new(Arc::new(store), recent, cache_pages.max(1));
        pager.load_header()?;
        pager.load_free_list()?;
        Ok(pager)
    }

    fn new(store: Arc<Store>, recent: usize, max_unsaved: usize) -> Pager {
        Pager {
            store,
            floor: NONE,
            cut: None,
            version: None,
            header: EMPTY,
            page_count: EMPTY.page_count,
            free: Vec::new(),
            freed: Vec::new(),
            kept: VecDeque::new(),
            fresh: HashSet::new(),
            earlier: HashSet::new(),
            released: Vec::new(),
            free_list_pages: Vec::new(),
            unsaved: HashMap::new(),
            queue: VecDeque::new(),
            max_unsaved,
            recent: vec![None; recent],
            pages_read: 0,
            cancelled: Arc::default(),
            broken: false,
        }
    }

    /// The last committed state, for other threads to read.
    pub fn version(&self) -> Arc<Version> {
        *self.store.versions().entry(self.header.commit).or_insert(0) += 1;
        Arc::new(Version {
            store: self.store.clone(),
            header: self.header,
        })
    }

    pub fn sort_memory(&self) -> usize {
        self.store.sort_memory.load(Ordering::Relaxed)
    }

    pub fn set_sort_memory(&self, bytes: usize) {
        self.store.sort_memory.store(bytes, Ordering::Relaxed);
    }

    /// The number of the last commit.
    pub fn commit_number(&self) -> u64 {
        self.header.commit
    }

    pub fn catalog_root(&self) -> PageId {
        self.header.state.catalog_root
    }

    /// What the last commit saved.
    pub fn state(&self) -> State {
        self.header.state
    }

    /// How many pages were asked for so far, from the cache or the disk.
    pub fn pages_read(&self) -> u64 {
        self.pages_read
    }

    // ---- reading and changing pages ----

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancelled.clone()
    }

    /// Long work without reading pages must call this from time to time.
    pub fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn read(&mut self, id: PageId) -> Result<Arc<Page>> {
        self.check_cancelled()?;
        self.pages_read += 1;
        let place = id as usize % self.recent.len();
        if let Some((found, page)) = &self.recent[place]
            && *found == id
        {
            return Ok(page.clone());
        }
        let page = match self.unsaved.get(&id) {
            Some(unsaved) => unsaved.page.clone(),
            None => self.read_saved(id)?,
        };
        self.recent[place] = Some((id, page.clone()));
        Ok(page)
    }

    fn read_saved(&self, id: PageId) -> Result<Arc<Page>> {
        if id < FIRST_PAGE || id >= self.page_count {
            return Err(Error::Corrupt(format!("page {id} does not exist")));
        }
        if let Some(page) = self.store.cache.get(id) {
            return Ok(page);
        }
        let mut page = [0; PAGE_SIZE];
        self.store.disk.read_at(offset(id), &mut page)?;
        if get_u32(&page, 0) != page_crc(id, &page) {
            return Err(Error::Corrupt(format!("bad checksum in page {id}")));
        }
        let page = Arc::new(page);
        self.store.cache.put(id, page.clone());
        Ok(page)
    }

    /// Stores a new page.
    pub fn add(&mut self, page: Page) -> Result<PageId> {
        let id = self.allocate()?;
        self.put(id, page)?;
        Ok(id)
    }

    /// Stores a new version of page `id` and returns where it now lives.
    pub fn replace(&mut self, id: PageId, page: Page) -> Result<PageId> {
        if self.fresh.contains(&id) {
            self.put(id, page)?;
            return Ok(id);
        }
        self.release(id);
        self.add(page)
    }

    /// Gives up a page that is no longer needed.
    pub fn release(&mut self, id: PageId) {
        if self.fresh.remove(&id) {
            self.recycle(id);
        } else {
            self.released.push(id);
        }
    }

    /// Makes a page that was never committed free again.
    fn recycle(&mut self, id: PageId) {
        self.unsaved.remove(&id); // nobody will read it, so do not write it
        self.free.push(id);
    }

    /// The failed commit may in fact be on disk, using pages that look free
    /// from here. So even writing to free pages must stop.
    fn check_not_broken(&self) -> Result<()> {
        if self.version.is_some() {
            return Err(Error::Query("this copy can only be read".into()));
        }
        if self.broken {
            return Err(Error::Query(
                "an earlier write failed; reopen the database".into(),
            ));
        }
        Ok(())
    }

    fn allocate(&mut self) -> Result<PageId> {
        self.check_not_broken()?;
        if self.free.is_empty() {
            self.reclaim();
        }
        let id = match self.free.pop_if(|id| *id >= self.floor) {
            Some(id) => id,
            None => {
                let id = self.page_count;
                self.page_count = id
                    .checked_add(1)
                    .ok_or_else(|| Error::Query("the database file is full".into()))?;
                id
            }
        };
        self.fresh.insert(id);
        Ok(id)
    }

    /// Frees the pages that no version needs any more.
    fn reclaim(&mut self) {
        if self.kept.is_empty() {
            return;
        }
        let oldest = self.store.versions().keys().next().copied();
        while let Some((commit, pages)) = self
            .kept
            .pop_front_if(|(commit, _)| oldest.is_none_or(|oldest| oldest >= *commit))
        {
            debug_assert!(commit <= self.header.commit);
            self.free.extend(pages);
        }
    }

    /// Remembers the new content of a page until it is written to the file.
    fn put(&mut self, id: PageId, page: Page) -> Result<()> {
        let page = Arc::new(page);
        let place = id as usize % self.recent.len();
        self.recent[place] = Some((id, page.clone()));
        let used = true;
        if self.unsaved.insert(id, Unsaved { page, used }).is_none() {
            self.queue.push_back(id);
        }
        while self.unsaved.len() > self.max_unsaved {
            self.write_one()?;
        }
        Ok(())
    }

    /// Makes room by writing a page early. A page changed since the last visit
    /// goes to the back of the queue, the first other one is written.
    ///
    /// This is safe before the commit: no saved version uses this place in the
    /// file.
    fn write_one(&mut self) -> Result<()> {
        while let Some(id) = self.queue.pop_front() {
            let Some(unsaved) = self.unsaved.get_mut(&id) else {
                continue;
            };
            if unsaved.used {
                unsaved.used = false;
                self.queue.push_back(id);
                continue;
            }
            if let Err(e) = self.store.write(id, &unsaved.page) {
                self.queue.push_back(id); // an earlier statement may need it
                return Err(e);
            }
            self.unsaved.remove(&id);
            break;
        }
        Ok(())
    }

    // ---- transactions ----

    /// Keeps what the statement did, as part of the open transaction.
    pub fn finish_statement(&mut self) {
        for id in std::mem::take(&mut self.released) {
            if self.earlier.remove(&id) {
                self.recycle(id);
            } else {
                self.freed.push(id);
            }
        }
        self.earlier.extend(self.fresh.drain());
    }

    /// Forgets what the statement did, but not the statements before it.
    pub fn undo_statement(&mut self) {
        self.released.clear();
        for id in std::mem::take(&mut self.fresh) {
            self.recycle(id);
        }
    }

    /// Takes the pages that the last saved version needs and the next one does
    /// not. Whoever takes them must see to it that they become free some day.
    pub fn take_given_up(&mut self) -> Vec<PageId> {
        self.finish_statement();
        std::mem::take(&mut self.freed)
    }

    /// Makes such pages free once the next commit has succeeded.
    pub fn free_after_commit(&mut self, pages: impl IntoIterator<Item = PageId>) {
        self.freed.extend(pages);
    }

    /// Commits without a change of anything but the catalog.
    pub fn commit(&mut self, catalog_root: PageId) -> Result<()> {
        let state = self.header.state;
        self.commit_state(State {
            catalog_root,
            ..state
        })
    }

    /// Makes all changes since the last commit permanent. After an error the
    /// caller must call `rollback`.
    pub fn commit_state(&mut self, state: State) -> Result<()> {
        self.check_not_broken()?;
        self.finish_statement();
        let free_list_pages = self.write_free_list()?;
        self.write_unsaved()?;
        // A page that was allocated and released again was never written. If it
        // is the last one, the file would look cut short.
        let disk = &*self.store.disk;
        if disk.len()? < offset(self.page_count) {
            write_page(disk, self.page_count - 1, &[0; PAGE_SIZE])?;
        }

        let header = Header {
            commit: self.header.commit + 1,
            page_count: self.page_count,
            free_list: free_list_pages.first().copied().unwrap_or(NONE),
            state,
        };
        self.broken = true; // until everything below has worked
        // This sync also covers copy 1 of the previous header, so one good
        // header exists while copy 0 is being overwritten.
        disk.sync()?;
        disk.write_at(offset(0), &encode_header(&header))?;
        disk.sync()?;
        // The change is now permanent. Copy 1 only guards against damage to
        // copy 0, so it can reach the disk later.
        let second = disk.write_at(offset(1), &encode_header(&header));
        self.broken = second.is_err();

        self.header = header;
        self.free_list_pages = free_list_pages;
        self.kept
            .push_back((header.commit, std::mem::take(&mut self.freed)));
        self.reclaim();
        self.fresh.clear();
        self.earlier.clear();
        self.floor = NONE;
        self.cut = None;
        Ok(())
    }

    /// Forgets all changes since the last commit.
    pub fn rollback(&mut self) {
        self.page_count = self.header.page_count;
        self.freed.clear();
        self.released.clear();
        self.free.extend(self.fresh.drain());
        self.free.extend(self.earlier.drain());
        let end = self.cut.take().unwrap_or(self.header.page_count);
        self.free.retain(|id| *id < end);
        self.free.extend(end..self.header.page_count);
        self.floor = NONE;
        self.unsaved.clear();
        self.queue.clear();
    }

    // ---- making the file smaller ----

    /// How many pages hold data, or are in use by older versions.
    fn used_pages(&self) -> u32 {
        self.page_count - FIRST_PAGE - self.free.len() as u32 // all are in the file
    }

    /// Until the next commit, new pages go to the lowest free places. With
    /// `leave_front` these begin only behind the room that all data needs, so
    /// that this room is free afterwards.
    pub fn start_moving(&mut self, leave_front: bool) {
        self.reclaim();
        if leave_front {
            let used = self.used_pages();
            self.floor = FIRST_PAGE + used + used / 100 + 8;
            self.free.extend(self.page_count..self.floor);
            self.page_count = self.page_count.max(self.floor);
        }
        self.free.sort_unstable_by(|a, b| b.cmp(a)); // taken from the back
        // The free places before the floor must not hide those behind it.
        let behind = self.free.partition_point(|id| *id >= self.floor);
        self.free.rotate_left(behind);
    }

    /// Gives the free pages at the end of the file back to the system. Nothing
    /// may have changed since the last commit.
    pub fn cut_end(&mut self) -> Result<()> {
        self.start_moving(false);
        let last = self.page_count - 1;
        let ids = self.free.iter().zip(0..);
        let count = ids.take_while(|(id, i)| **id == last - i).count();
        self.free.drain(..count);
        self.page_count -= count as u32;
        self.cut = Some(self.page_count);
        self.commit(self.catalog_root())?;
        // No header and no version knows the pages behind the end any more.
        let end = offset(self.page_count);
        if self.store.disk.len()? > end {
            self.store.disk.set_len(end)?;
            self.store.disk.sync()?;
        }
        Ok(())
    }

    /// Waits until nobody reads a version older than the last commit.
    pub fn wait_for_readers(&self, limit: Duration) -> Result<()> {
        let until = Instant::now() + limit;
        loop {
            let oldest = self.store.versions().keys().next().copied();
            if oldest.is_none_or(|oldest| oldest >= self.header.commit) {
                return Ok(());
            }
            self.check_cancelled()?;
            if Instant::now() >= until {
                return Err(Error::Query(
                    "a query that began earlier still needs the old pages; try again when it is done"
                        .into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Everything written so far will survive a power cut.
    pub fn sync(&self) -> Result<()> {
        Ok(self.store.disk.sync()?)
    }

    /// Checks that each page of the file is either free or among `used`, and
    /// not both. Gives the number of all pages and of the free ones.
    pub fn check_pages(&self, used: &[PageId]) -> Result<(u32, u32)> {
        let mut seen = vec![false; self.page_count as usize];
        let kept = self.kept.iter().flat_map(|(_, ids)| ids);
        let free = self.free.iter().chain(&self.freed).chain(&self.released);
        let free: Vec<PageId> = free.chain(kept).copied().collect();
        let headers = 0..FIRST_PAGE;
        let others = used.iter().chain(&free).chain(&self.free_list_pages);
        for id in others.copied().chain(headers) {
            match seen.get_mut(id as usize) {
                None => return Err(Error::Corrupt(format!("page {id} does not exist"))),
                Some(true) => {
                    return Err(Error::Corrupt(format!("page {id} is used for two things")));
                }
                Some(seen) => *seen = true,
            }
        }
        if let Some(id) = seen.iter().position(|seen| !seen) {
            return Err(Error::Corrupt(format!("page {id} is lost")));
        }
        Ok((self.page_count, free.len() as u32))
    }

    fn write_unsaved(&mut self) -> Result<()> {
        let mut pages: Vec<_> = self.unsaved.iter().collect();
        pages.sort_unstable_by_key(|(id, _)| **id); // in file order, which disks like
        for (id, unsaved) in pages {
            self.store.write(*id, &unsaved.page)?;
        }
        self.unsaved.clear();
        self.queue.clear();
        Ok(())
    }

    // ---- free list ----

    /// Saves which pages are free after this commit; returns the pages used.
    fn write_free_list(&mut self) -> Result<Vec<PageId>> {
        self.freed.extend_from_slice(&self.free_list_pages);
        let kept: Vec<PageId> = self.kept.iter().flat_map(|(_, ids)| ids).copied().collect();
        let mut pages = Vec::new();
        // Taking a page for the list may shorten the list, so count each time.
        while pages.len() * FREE_IDS_PER_PAGE < self.free.len() + self.freed.len() + kept.len() {
            pages.push(self.allocate()?);
        }
        // When the file is opened again, no version of it is being read.
        let ids = self.free.iter().chain(&self.freed).chain(&kept);
        let ids: Vec<PageId> = ids.copied().collect();
        let mut chunks = ids.chunks(FREE_IDS_PER_PAGE);
        for (i, id) in pages.iter().enumerate() {
            let chunk = chunks.next().unwrap_or(&[]);
            let mut page = new_page(KIND_FREE_LIST, chunk.len());
            put_u32(&mut page, 8, pages.get(i + 1).copied().unwrap_or(NONE));
            for (j, free_id) in chunk.iter().enumerate() {
                put_u32(&mut page, FREE_IDS_AT + j * 4, *free_id);
            }
            self.put(*id, page)?;
        }
        Ok(pages)
    }

    fn load_free_list(&mut self) -> Result<()> {
        let mut next = self.header.free_list;
        while next != NONE {
            let page = self.read(next)?;
            let count = get_u16(&*page, 6);
            if page[4] != KIND_FREE_LIST
                || count > FREE_IDS_PER_PAGE
                || self.free_list_pages.len() >= self.page_count as usize
            {
                return Err(Error::Corrupt("bad free list".into()));
            }
            self.free_list_pages.push(next);
            self.free
                .extend((0..count).map(|i| get_u32(&*page, FREE_IDS_AT + i * 4)));
            next = get_u32(&*page, 8);
        }
        Ok(())
    }

    // ---- header ----

    fn load_header(&mut self) -> Result<()> {
        let disk = &*self.store.disk;
        let len = disk.len()?;
        // Enough to hold both headers, zero-filled where the file is shorter.
        let mut start = vec![0; 2 * PAGE_SIZE];
        let present = len.min(start.len() as u64) as usize;
        disk.read_at(0, &mut start[..present])?;

        if start.starts_with(OLD_MAGIC) {
            return Err(Error::Query(
                "this file was made by gzSQL 0.1, whose format is no longer supported".into(),
            ));
        }
        // Also if it is only one of them: the other one is then the version before.
        if [0, 1].iter().any(|i| is_newer(&start[i * PAGE_SIZE..])) {
            return Err(Error::Query(
                "this file needs a newer version of gzSQL".into(),
            ));
        }
        let copies = [0, 1].map(|i| decode_header(&start[i * PAGE_SIZE..]));
        let newest = copies.iter().flatten().max_by_key(|h| h.commit).copied();

        let header = match newest {
            Some(header) => header,
            None if is_unfinished_new_file(&start, len) && !disk.is_read_only() => EMPTY,
            None if is_unfinished_new_file(&start, len) => {
                return Err(Error::Corrupt("the file is empty".into()));
            }
            None if start.starts_with(MAGIC_START) => {
                return Err(Error::Corrupt("both copies of the header are bad".into()));
            }
            None => return Err(Error::Corrupt("this is not a gzSQL file".into())),
        };
        // Without pages there is nothing to miss: only the headers, checked above.
        if header.page_count > FIRST_PAGE && len < offset(header.page_count) {
            return Err(Error::Corrupt("the end of the file is missing".into()));
        }

        // `commit` relies on copy 1 being good before it overwrites copy 0.
        // Fix one copy at a time, so that a crash here cannot lose both.
        for (i, copy) in copies.iter().enumerate() {
            if *copy != Some(header) && !disk.is_read_only() {
                disk.write_at(offset(i as PageId), &encode_header(&header))?;
                disk.sync()?;
            }
        }
        self.header = header;
        self.page_count = header.page_count;
        Ok(())
    }
}

/// True for an empty file and for one whose creation was cut short: it holds
/// parts of the first two headers and nothing else.
fn is_unfinished_new_file(start: &[u8], len: u64) -> bool {
    let image = encode_header(&EMPTY).repeat(2);
    let expected = start.iter().zip(&image).all(|(b, e)| *b == 0 || b == e);
    len <= image.len() as u64 && expected
}

fn encode_header(header: &Header) -> Page {
    let mut page = [0; PAGE_SIZE];
    page[..8].copy_from_slice(MAGIC);
    page[8..16].copy_from_slice(&header.commit.to_le_bytes());
    put_u32(&mut page, 16, header.page_count);
    let state = &header.state;
    put_u32(&mut page, 20, state.catalog_root);
    put_u32(&mut page, 24, header.free_list);
    put_u32(&mut page, 28, state.history_root);
    page[32..40].copy_from_slice(&state.time.to_le_bytes());
    page[40..48].copy_from_slice(&state.keep.to_le_bytes());
    page[48..56].copy_from_slice(&state.last_id.to_le_bytes());
    let crc = crc32(&[&page[..HEADER_CRC_AT]]);
    put_u32(&mut page, HEADER_CRC_AT, crc);
    page
}

/// Whether a good header tells that this program does not know enough.
fn is_newer(bytes: &[u8]) -> bool {
    let bytes = &bytes[..PAGE_SIZE];
    bytes.starts_with(MAGIC_START)
        && crc32(&[&bytes[..HEADER_CRC_AT]]) == get_u32(bytes, HEADER_CRC_AT)
        && (!bytes.starts_with(MAGIC) || get_u64(bytes, NEEDS_AT) != 0)
}

fn decode_header(bytes: &[u8]) -> Option<Header> {
    let has_history = !bytes.starts_with(MAGIC_2);
    let crc_at = match bytes.first_chunk()? {
        MAGIC => HEADER_CRC_AT,
        MAGIC_3 => HEADER_CRC_AT_3,
        MAGIC_2 => HEADER_CRC_AT_2,
        _ => return None,
    };
    if crc32(&[&bytes[..crc_at]]) != get_u32(bytes, crc_at) {
        return None;
    }
    let mut state = State {
        catalog_root: get_u32(bytes, 20),
        ..EMPTY.state
    };
    if has_history {
        state.history_root = get_u32(bytes, 28);
        state.time = get_u64(bytes, 32) as i64;
        state.keep = get_u64(bytes, 40) as i64;
        state.last_id = get_u64(bytes, 48);
    }
    Some(Header {
        commit: get_u64(bytes, 8),
        page_count: get_u32(bytes, 16),
        free_list: get_u32(bytes, 24),
        state,
    })
}

// ---- helpers ----

/// An empty page; its CRC is filled in when it is written to the file.
pub fn new_page(kind: u8, count: usize) -> Page {
    let mut page = [0; PAGE_SIZE];
    page[4] = kind;
    put_u16(&mut page, 6, count);
    page
}

pub fn get_u16(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

pub fn get_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn get_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from(get_u32(bytes, at)) | u64::from(get_u32(bytes, at + 4)) << 32
}

/// `value` is always a count or position inside one page, so it fits.
pub fn put_u16(bytes: &mut [u8], at: usize, value: usize) {
    bytes[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
}

pub fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

fn offset(id: PageId) -> u64 {
    u64::from(id) * PAGE_SIZE as u64
}

fn write_page(disk: &dyn Disk, id: PageId, page: &Page) -> Result<()> {
    let mut bytes = *page;
    put_u32(&mut bytes, 0, page_crc(id, page));
    disk.write_at(offset(id), &bytes)?;
    Ok(())
}

fn page_crc(id: PageId, page: &Page) -> u32 {
    crc32(&[&id.to_le_bytes(), &page[4..]])
}

/// CRC-32 (the one used by gzip and PNG) of several pieces, as if joined.
fn crc32(pieces: &[&[u8]]) -> u32 {
    let mut crc = u32::MAX;
    for piece in pieces {
        // Eight bytes at a time: each table tells what a byte does that many
        // places before the end of them.
        let (chunks, rest) = piece.as_chunks::<8>();
        for chunk in chunks {
            let [a, b, c, d, e, f, g, h] = *chunk;
            let [a, b, c, d] = (crc ^ u32::from_le_bytes([a, b, c, d])).to_le_bytes();
            crc = [h, g, f, e, d, c, b, a]
                .iter()
                .zip(&CRC_TABLES)
                .fold(0, |crc, (byte, table)| crc ^ table[usize::from(*byte)]);
        }
        for byte in rest {
            crc = (crc >> 8) ^ CRC_TABLES[0][usize::from(crc as u8 ^ byte)];
        }
    }
    !crc
}

/// The effect of each possible byte, and of the same followed by one to seven
/// zeros; worked out by the compiler.
static CRC_TABLES: [[u32; 256]; 8] = {
    let mut tables = [[0; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            bit += 1;
        }
        tables[0][i] = crc;
        i += 1;
    }
    let mut zeros = 1;
    while zeros < 8 {
        let mut i = 0;
        while i < 256 {
            let before = tables[zeros - 1][i];
            tables[zeros][i] = (before >> 8) ^ tables[0][(before & 0xFF) as usize];
            i += 1;
        }
        zeros += 1;
    }
    tables
};

#[cfg(test)]
impl Pager {
    /// Every page that is neither in use by the trees nor lost.
    pub fn spare_pages(&self) -> usize {
        let free = self.free.len() + self.freed.len() + self.released.len();
        let kept: usize = self.kept.iter().map(|(_, ids)| ids.len()).sum();
        free + kept + self.free_list_pages.len() + FIRST_PAGE as usize
    }

    pub fn page_count(&self) -> usize {
        self.page_count as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[&[0xFF; 32]]), 0xFF6C_AB0B);
    }

    #[test]
    fn header_survives_encoding() {
        let header = Header {
            commit: u64::MAX - 5,
            page_count: 9,
            free_list: 8,
            state: State {
                catalog_root: 7,
                history_root: 6,
                time: -5,
                keep: i64::MAX,
                last_id: u64::MAX - 4,
            },
        };
        assert_eq!(decode_header(&encode_header(&header)), Some(header));
    }
}
