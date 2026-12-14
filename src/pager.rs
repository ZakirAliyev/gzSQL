//! Splits the file into 4 KB pages, keeps recently used ones in memory, and
//! makes each group of changes (a transaction) happen completely or not at all.
//! Inside a transaction, a failed statement can be undone on its own.
//!
//! A saved page is never changed in place. A changed page is written to a free
//! place ("copy on write"), and only then does the header switch to the new
//! version. A crash before the switch leaves the old version untouched.
//!
//! ```text
//! page 0, 1  two copies of the header: magic, commit number, page count,
//!            catalog root, first free-list page, CRC
//! page 2..   CRC (u32) | kind (u8) | unused (u8) | count (u16) | content
//! ```
//!
//! All numbers are little-endian. The CRC also covers the page number, so a
//! page that landed in the wrong place is noticed too.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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

const MAGIC: &[u8; 8] = b"GZSQL002";
const OLD_MAGIC: &[u8; 8] = b"GZSQL001";
const HEADER_CRC_AT: usize = 28;

/// A free-list page holds the next page's number at 8, then free page numbers.
const FREE_IDS_AT: usize = 12;
const FREE_IDS_PER_PAGE: usize = (PAGE_SIZE - FREE_IDS_AT) / 4;

#[derive(Debug, Clone, Copy, PartialEq)]
struct Header {
    commit: u64,
    page_count: u32,
    catalog_root: PageId,
    free_list: PageId,
}

const EMPTY: Header = Header {
    commit: 0,
    page_count: FIRST_PAGE,
    catalog_root: NONE,
    free_list: NONE,
};

struct Frame {
    page: Rc<Page>,
    /// Not written to the file yet.
    dirty: bool,
    /// Read since the evictor last passed by.
    used: bool,
}

pub struct Pager {
    disk: Box<dyn Disk>,
    /// The last committed state.
    header: Header,
    page_count: u32,

    /// Pages that may be overwritten now.
    free: Vec<PageId>,
    /// Pages the last commit still needs; free once the next one succeeds.
    freed: Vec<PageId>,
    /// Pages allocated by this statement; these may be changed in place.
    fresh: HashSet<PageId>,
    /// Pages allocated by earlier statements of this transaction. They are
    /// copied like saved ones, so that a failed statement can be undone.
    earlier: HashSet<PageId>,
    /// Pages this statement gave up; still needed if it fails.
    released: Vec<PageId>,
    /// Pages that hold the committed free list itself.
    free_list_pages: Vec<PageId>,

    frames: HashMap<PageId, Frame>,
    /// Eviction order; holds every key of `frames` exactly once.
    queue: VecDeque<PageId>,
    capacity: usize,
    pages_read: u64,

    /// Set from another thread to stop the running statement.
    cancelled: Arc<AtomicBool>,
    /// Set when a commit failed halfway, so what is on disk is unknown.
    broken: bool,
}

impl Pager {
    pub fn open(disk: Box<dyn Disk>, cache_pages: usize) -> Result<Pager> {
        let mut pager = Pager {
            disk,
            header: EMPTY,
            page_count: EMPTY.page_count,
            free: Vec::new(),
            freed: Vec::new(),
            fresh: HashSet::new(),
            earlier: HashSet::new(),
            released: Vec::new(),
            free_list_pages: Vec::new(),
            frames: HashMap::new(),
            queue: VecDeque::new(),
            capacity: cache_pages.max(1),
            pages_read: 0,
            cancelled: Arc::default(),
            broken: false,
        };
        pager.load_header()?;
        pager.load_free_list()?;
        Ok(pager)
    }

    pub fn catalog_root(&self) -> PageId {
        self.header.catalog_root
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

    pub fn read(&mut self, id: PageId) -> Result<Rc<Page>> {
        self.check_cancelled()?;
        self.pages_read += 1;
        if let Some(frame) = self.frames.get_mut(&id) {
            frame.used = true;
            return Ok(frame.page.clone());
        }
        if id < FIRST_PAGE || id >= self.page_count {
            return Err(Error::Corrupt(format!("page {id} does not exist")));
        }
        let mut page = [0; PAGE_SIZE];
        self.disk.read_at(offset(id), &mut page)?;
        if get_u32(&page, 0) != page_crc(id, &page) {
            return Err(Error::Corrupt(format!("bad checksum in page {id}")));
        }
        let page = Rc::new(page);
        self.cache(id, page.clone(), false)?;
        Ok(page)
    }

    /// Stores a new page.
    pub fn add(&mut self, page: Page) -> Result<PageId> {
        let id = self.allocate()?;
        self.cache(id, Rc::new(page), true)?;
        Ok(id)
    }

    /// Stores a new version of page `id` and returns where it now lives.
    pub fn replace(&mut self, id: PageId, page: Page) -> Result<PageId> {
        if self.fresh.contains(&id) {
            self.cache(id, Rc::new(page), true)?;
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
        if let Some(frame) = self.frames.get_mut(&id) {
            frame.dirty = false; // nobody will read it, so do not write it
        }
        self.free.push(id);
    }

    /// The failed commit may in fact be on disk, using pages that look free
    /// from here. So even writing to free pages must stop.
    fn check_not_broken(&self) -> Result<()> {
        if self.broken {
            return Err(Error::Query(
                "an earlier write failed; reopen the database".into(),
            ));
        }
        Ok(())
    }

    fn allocate(&mut self) -> Result<PageId> {
        self.check_not_broken()?;
        let id = match self.free.pop() {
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

    // ---- cache ----

    fn cache(&mut self, id: PageId, page: Rc<Page>, dirty: bool) -> Result<()> {
        let used = true;
        let frame = Frame { page, dirty, used };
        if self.frames.insert(id, frame).is_none() {
            self.queue.push_back(id);
        }
        while self.frames.len() > self.capacity {
            self.evict_one()?;
        }
        Ok(())
    }

    /// "Second chance": a page used since the last visit goes to the back of
    /// the queue, the first unused one leaves.
    fn evict_one(&mut self) -> Result<()> {
        while let Some(id) = self.queue.pop_front() {
            let Some(frame) = self.frames.get_mut(&id) else {
                continue;
            };
            if frame.used {
                frame.used = false;
                self.queue.push_back(id);
                continue;
            }
            // Writing before the commit is safe: the old version does not use
            // this place in the file.
            if frame.dirty
                && let Err(e) = write_page(&mut *self.disk, id, &frame.page)
            {
                self.queue.push_back(id); // an earlier statement may need it
                return Err(e);
            }
            self.frames.remove(&id);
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

    /// Makes all changes since the last commit permanent. After an error the
    /// caller must call `rollback`.
    pub fn commit(&mut self, catalog_root: PageId) -> Result<()> {
        self.check_not_broken()?;
        self.finish_statement();
        let free_list_pages = self.write_free_list()?;
        self.write_dirty_pages()?;
        // A page that was allocated and released again was never written. If it
        // is the last one, the file would look cut short.
        if self.disk.len()? < offset(self.page_count) {
            write_page(&mut *self.disk, self.page_count - 1, &[0; PAGE_SIZE])?;
        }

        let header = Header {
            commit: self.header.commit + 1,
            page_count: self.page_count,
            catalog_root,
            free_list: free_list_pages.first().copied().unwrap_or(NONE),
        };
        self.broken = true; // until everything below has worked
        // This sync also covers copy 1 of the previous header, so one good
        // header exists while copy 0 is being overwritten.
        self.disk.sync()?;
        self.disk.write_at(offset(0), &encode_header(&header))?;
        self.disk.sync()?;
        // The change is now permanent. Copy 1 only guards against damage to
        // copy 0, so it can reach the disk later.
        let second = self.disk.write_at(offset(1), &encode_header(&header));
        self.broken = second.is_err();

        self.header = header;
        self.free_list_pages = free_list_pages;
        self.free.append(&mut self.freed);
        self.fresh.clear();
        self.earlier.clear();
        Ok(())
    }

    /// Forgets all changes since the last commit.
    pub fn rollback(&mut self) {
        self.page_count = self.header.page_count;
        self.freed.clear();
        self.released.clear();
        self.free.extend(self.fresh.drain());
        self.free.extend(self.earlier.drain());
        self.free.retain(|id| *id < self.header.page_count);
        self.frames.clear();
        self.queue.clear();
    }

    fn write_dirty_pages(&mut self) -> Result<()> {
        let dirty = self.frames.iter().filter(|(_, f)| f.dirty);
        let mut ids: Vec<PageId> = dirty.map(|(id, _)| *id).collect();
        ids.sort_unstable(); // in file order, which disks like
        for id in ids {
            if let Some(frame) = self.frames.get_mut(&id) {
                write_page(&mut *self.disk, id, &frame.page)?;
                frame.dirty = false;
            }
        }
        Ok(())
    }

    // ---- free list ----

    /// Saves which pages are free after this commit; returns the pages used.
    fn write_free_list(&mut self) -> Result<Vec<PageId>> {
        self.freed.extend_from_slice(&self.free_list_pages);
        let mut pages = Vec::new();
        // Taking a page for the list may shorten the list, so count each time.
        while pages.len() * FREE_IDS_PER_PAGE < self.free.len() + self.freed.len() {
            pages.push(self.allocate()?);
        }
        let ids: Vec<PageId> = self.free.iter().chain(&self.freed).copied().collect();
        let mut chunks = ids.chunks(FREE_IDS_PER_PAGE);
        for (i, id) in pages.iter().enumerate() {
            let chunk = chunks.next().unwrap_or(&[]);
            let mut page = new_page(KIND_FREE_LIST, chunk.len());
            put_u32(&mut page, 8, pages.get(i + 1).copied().unwrap_or(NONE));
            for (j, free_id) in chunk.iter().enumerate() {
                put_u32(&mut page, FREE_IDS_AT + j * 4, *free_id);
            }
            self.cache(*id, Rc::new(page), true)?;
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
        let len = self.disk.len()?;
        // Enough to hold both headers, zero-filled where the file is shorter.
        let mut start = vec![0; 2 * PAGE_SIZE];
        let present = len.min(start.len() as u64) as usize;
        self.disk.read_at(0, &mut start[..present])?;

        if start.starts_with(OLD_MAGIC) {
            return Err(Error::Query(
                "this file was made by GZSql 0.1, whose format is no longer supported".into(),
            ));
        }
        let copies = [0, 1].map(|i| decode_header(&start[i * PAGE_SIZE..]));
        let newest = copies.iter().flatten().max_by_key(|h| h.commit).copied();

        let header = match newest {
            Some(header) => header,
            None if is_unfinished_new_file(&start, len) => EMPTY,
            None if start.starts_with(MAGIC) => {
                return Err(Error::Corrupt("both copies of the header are bad".into()));
            }
            None => return Err(Error::Corrupt("this is not a GZSql file".into())),
        };
        // Without pages there is nothing to miss: only the headers, checked above.
        if header.page_count > FIRST_PAGE && len < offset(header.page_count) {
            return Err(Error::Corrupt("the end of the file is missing".into()));
        }

        // `commit` relies on copy 1 being good before it overwrites copy 0.
        // Fix one copy at a time, so that a crash here cannot lose both.
        for (i, copy) in copies.iter().enumerate() {
            if *copy != Some(header) {
                self.disk
                    .write_at(offset(i as PageId), &encode_header(&header))?;
                self.disk.sync()?;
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
    put_u32(&mut page, 20, header.catalog_root);
    put_u32(&mut page, 24, header.free_list);
    let crc = crc32(&[&page[..HEADER_CRC_AT]]);
    put_u32(&mut page, HEADER_CRC_AT, crc);
    page
}

fn decode_header(bytes: &[u8]) -> Option<Header> {
    let valid = bytes.starts_with(MAGIC)
        && crc32(&[&bytes[..HEADER_CRC_AT]]) == get_u32(bytes, HEADER_CRC_AT);
    valid.then(|| Header {
        commit: u64::from(get_u32(bytes, 8)) | u64::from(get_u32(bytes, 12)) << 32,
        page_count: get_u32(bytes, 16),
        catalog_root: get_u32(bytes, 20),
        free_list: get_u32(bytes, 24),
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

fn write_page(disk: &mut dyn Disk, id: PageId, page: &Page) -> Result<()> {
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
    for byte in pieces.iter().copied().flatten() {
        crc = (crc >> 8) ^ CRC_TABLE[usize::from(crc as u8 ^ byte)];
    }
    !crc
}

/// The effect of each possible byte, worked out by the compiler.
static CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

#[cfg(test)]
impl Pager {
    /// Every page that is neither in use by the trees nor lost.
    pub fn spare_pages(&self) -> usize {
        let free = self.free.len() + self.freed.len() + self.released.len();
        free + self.free_list_pages.len() + FIRST_PAGE as usize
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
    }

    #[test]
    fn header_survives_encoding() {
        let header = Header {
            commit: u64::MAX - 5,
            page_count: 9,
            catalog_root: 7,
            free_list: 8,
        };
        assert_eq!(decode_header(&encode_header(&header)), Some(header));
    }
}
