//! A B+Tree: a sorted map from byte keys to byte values, stored in pages.
//!
//! Leaves hold the entries. Inner nodes hold, for each child, the smallest key
//! that child may contain (for the first child it is ignored). Because saved pages never change, replacing a leaf
//! also replaces its parents up to the root, so every insert moves the root.
//! For the same reason leaves do not link to each other: one changed leaf
//! would force rewriting all of them.
//!
//! ```text
//! node       = page header (8 bytes) | (count + 1) cell positions (u16) | cells
//! inner cell = key length (u16) | key | child page (u32)
//! leaf cell  = key length (u16) | key | value length (u32) | value, or the
//!              first overflow page (u32) when the value is large
//! overflow   = page header | next page (u32) | part of the value
//! ```

use std::borrow::Cow;
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::pager::{
    KIND_INNER, KIND_LEAF, KIND_OVERFLOW, NONE, PAGE_SIZE, Page, PageId, Pager, get_u16, get_u32,
    new_page, put_u16, put_u32,
};

pub const MAX_KEY: usize = 600;
/// Key plus value above this go to overflow pages. It keeps every cell under a
/// quarter of a page, so a full node can always be split into two that fit.
const MAX_INLINE: usize = 1000;

/// Deleting merges a node this small with a neighbour, if the result leaves
/// enough room that the next few inserts do not split it again.
const SMALL_NODE: usize = PAGE_SIZE / 4;
const MERGED_NODE: usize = PAGE_SIZE * 3 / 4;

const POSITIONS_AT: usize = 8;
const OVERFLOW_DATA_AT: usize = 12;
const OVERFLOW_DATA: usize = PAGE_SIZE - OVERFLOW_DATA_AT;

struct Node(Arc<Page>);

impl Node {
    fn read(pager: &mut Pager, id: PageId) -> Result<Node> {
        let page = pager.read(id)?;
        match page[4] {
            KIND_LEAF | KIND_INNER => Ok(Node(page)),
            _ => Err(Error::Corrupt(format!("page {id} is not a tree node"))),
        }
    }

    fn is_leaf(&self) -> bool {
        self.0[4] == KIND_LEAF
    }

    fn count(&self) -> usize {
        get_u16(&*self.0, 6)
    }

    fn cell(&self, i: usize) -> &[u8] {
        let position = |i| get_u16(&*self.0, POSITIONS_AT + i * 2);
        &self.0[position(i)..position(i + 1)]
    }

    fn cells(&self) -> Vec<&[u8]> {
        (0..self.count()).map(|i| self.cell(i)).collect()
    }

    fn key(&self, i: usize) -> &[u8] {
        cell_key(self.cell(i))
    }

    /// The part of a cell after its key.
    fn rest(&self, i: usize) -> &[u8] {
        let cell = self.cell(i);
        &cell[2 + get_u16(cell, 0)..]
    }

    fn child(&self, i: usize) -> PageId {
        get_u32(self.rest(i), 0)
    }

    /// `Ok(position)` of the key, or `Err(position)` where it would go.
    fn search(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        let (mut low, mut high) = (0, self.count());
        while low < high {
            let middle = (low + high) / 2;
            match self.key(middle).cmp(key) {
                std::cmp::Ordering::Equal => return Ok(middle),
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
            }
        }
        Err(low)
    }

    /// Which child of an inner node may contain the key.
    fn child_index(&self, key: &[u8]) -> usize {
        match self.search(key) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        }
    }
}

fn cell_key(cell: &[u8]) -> &[u8] {
    &cell[2..2 + get_u16(cell, 0)]
}

pub fn get(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<Option<Vec<u8>>> {
    get_with(pager, root, key, |value| Ok(value.to_vec()))
}

/// Lends out the value of a key instead of copying it.
pub fn get_with<T>(
    pager: &mut Pager,
    root: PageId,
    key: &[u8],
    read: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<Option<T>> {
    if root == NONE {
        return Ok(None);
    }
    let mut node = Node::read(pager, root)?;
    while !node.is_leaf() {
        node = Node::read(pager, node.child(node.child_index(key)))?;
    }
    match node.search(key) {
        Ok(i) => read(&read_value(pager, &node, i)?).map(Some),
        Err(_) => Ok(None),
    }
}

/// Adds an entry, or replaces the value if the key exists. `root` is updated;
/// `NONE` is an empty tree.
pub fn insert(pager: &mut Pager, root: &mut PageId, key: &[u8], value: &[u8]) -> Result<()> {
    assert!(key.len() <= MAX_KEY, "key of {} bytes", key.len());
    let cell = leaf_cell(pager, key, value)?;
    if *root == NONE {
        *root = pager.add(build_node(KIND_LEAF, &[&cell]))?;
        return Ok(());
    }
    let (left, split) = insert_below(pager, *root, key, &cell)?;
    *root = match split {
        None => left,
        // The old root became two nodes: the tree grows one level.
        Some((right_key, right)) => {
            let cells = [inner_cell(b"", left), inner_cell(&right_key, right)];
            pager.add(build_node(KIND_INNER, &[&cells[0], &cells[1]]))?
        }
    };
    Ok(())
}

/// A node that became too big: the new right half and its smallest key.
type Split = Option<(Vec<u8>, PageId)>;

/// Returns the node's new page and its right half if it had to be split.
fn insert_below(pager: &mut Pager, id: PageId, key: &[u8], cell: &[u8]) -> Result<(PageId, Split)> {
    let node = Node::read(pager, id)?;
    let mut cells = node.cells();

    if node.is_leaf() {
        let at = match node.search(key) {
            Ok(i) => {
                release_overflow(pager, &node, i)?;
                cells[i] = cell;
                i
            }
            Err(i) => {
                cells.insert(i, cell);
                i
            }
        };
        return write_node(pager, id, KIND_LEAF, &cells, at);
    }

    let i = node.child_index(key);
    let (child, split) = insert_below(pager, node.child(i), key, cell)?;
    if child == node.child(i) && split.is_none() {
        return Ok((id, None)); // the child was changed in place
    }
    let left = inner_cell(node.key(i), child);
    cells[i] = &left;
    let right = split.map(|(key, child)| inner_cell(&key, child));
    if let Some(right) = &right {
        cells.insert(i + 1, right);
    }
    let at = i + usize::from(right.is_some());
    write_node(pager, id, KIND_INNER, &cells, at)
}

/// Writes the cells in place of node `id`, as two nodes if one is too small.
/// `changed` is the cell that was just added or replaced.
fn write_node(
    pager: &mut Pager,
    id: PageId,
    kind: u8,
    cells: &[&[u8]],
    changed: usize,
) -> Result<(PageId, Split)> {
    if node_size(cells) <= PAGE_SIZE {
        return Ok((pager.replace(id, build_node(kind, cells))?, None));
    }
    let middle = if changed == cells.len() - 1 {
        // Keys that arrive in order always go last. Leaving the left node full
        // instead of half empty makes such a tree about half the size.
        changed
    } else {
        let half = node_size(cells) / 2;
        let fits = |n: &usize| node_size(&cells[..*n]) <= half;
        (1..cells.len()).take_while(fits).last().unwrap_or(1)
    };
    let (left, right) = cells.split_at(middle);
    let right_id = pager.add(build_node(kind, right))?;
    let left_id = pager.replace(id, build_node(kind, left))?;
    Ok((left_id, Some((cell_key(right[0]).to_vec(), right_id))))
}

/// Removes an entry. Returns false if the key is not there.
pub fn delete(pager: &mut Pager, root: &mut PageId, key: &[u8]) -> Result<bool> {
    if *root == NONE {
        return Ok(false);
    }
    let Some(mut id) = delete_below(pager, *root, key)? else {
        return Ok(false);
    };
    // A root with a single child is a useless level.
    while id != NONE {
        let node = Node::read(pager, id)?;
        if node.is_leaf() || node.count() > 1 {
            break;
        }
        pager.release(id);
        id = node.child(0);
    }
    *root = id;
    Ok(true)
}

/// Gives up all pages of a tree. Its root must not be used afterwards.
pub fn clear(pager: &mut Pager, root: PageId) -> Result<()> {
    if root == NONE {
        return Ok(());
    }
    let node = Node::read(pager, root)?;
    for i in 0..node.count() {
        if node.is_leaf() {
            release_overflow(pager, &node, i)?;
        } else {
            clear(pager, node.child(i))?;
        }
    }
    pager.release(root);
    Ok(())
}

/// Returns the node's new page, or `NONE` inside if nothing is left of it.
/// `None` means that the key was not found.
fn delete_below(pager: &mut Pager, id: PageId, key: &[u8]) -> Result<Option<PageId>> {
    let node = Node::read(pager, id)?;
    let mut cells = node.cells();

    if node.is_leaf() {
        let Ok(i) = node.search(key) else {
            return Ok(None);
        };
        release_overflow(pager, &node, i)?;
        cells.remove(i);
        return write_or_release(pager, id, KIND_LEAF, &cells).map(Some);
    }

    let i = node.child_index(key);
    let Some(child) = delete_below(pager, node.child(i), key)? else {
        return Ok(None);
    };
    if child == NONE {
        cells.remove(i);
        return write_or_release(pager, id, KIND_INNER, &cells).map(Some);
    }
    let (at, merged) = match merge_child(pager, &node, i, child)? {
        Some((left, merged)) => {
            cells.remove(left + 1);
            (left, merged)
        }
        None if child == node.child(i) => return Ok(Some(id)), // changed in place
        None => (i, child),
    };
    let cell = inner_cell(node.key(at), merged);
    cells[at] = &cell;
    write_or_release(pager, id, KIND_INNER, &cells).map(Some)
}

fn write_or_release(pager: &mut Pager, id: PageId, kind: u8, cells: &[&[u8]]) -> Result<PageId> {
    if cells.is_empty() {
        pager.release(id);
        return Ok(NONE);
    }
    pager.replace(id, build_node(kind, cells))
}

/// Joins child `i`, now stored in page `child`, with a neighbour if it became
/// small. Returns the position of the left one of the two and the joined page.
fn merge_child(
    pager: &mut Pager,
    parent: &Node,
    i: usize,
    child: PageId,
) -> Result<Option<(usize, PageId)>> {
    let node = Node::read(pager, child)?;
    if node_size(&node.cells()) > SMALL_NODE {
        return Ok(None);
    }
    for left in [i.checked_sub(1), Some(i)].into_iter().flatten() {
        if left + 1 >= parent.count() {
            continue;
        }
        let page = |at| if at == i { child } else { parent.child(at) };
        let (left_id, right_id) = (page(left), page(left + 1));
        let left_node = Node::read(pager, left_id)?;
        let right_node = Node::read(pager, right_id)?;

        let mut cells = left_node.cells();
        let mut right_cells = right_node.cells();
        // The first key of an inner node is not kept exact. In the middle of a
        // node it must be, and the parent knows the right one.
        let first;
        if !right_node.is_leaf() {
            first = inner_cell(parent.key(left + 1), right_node.child(0));
            right_cells[0] = &first;
        }
        cells.extend(right_cells);
        if node_size(&cells) <= MERGED_NODE {
            let kind = if left_node.is_leaf() {
                KIND_LEAF
            } else {
                KIND_INNER
            };
            let merged = pager.replace(left_id, build_node(kind, &cells))?;
            pager.release(right_id);
            return Ok(Some((left, merged)));
        }
    }
    Ok(None)
}

/// Makes a tree from entries that come in the order of their keys. Its nodes are
/// as full as possible, and neighbours are written one after the other.
#[derive(Default)]
pub struct Builder {
    /// The node of each level that is still being filled, leaves first.
    levels: Vec<Unfinished>,
}

#[derive(Default)]
struct Unfinished {
    cells: Vec<Vec<u8>>,
    /// What `node_size` says about them.
    size: usize,
}

impl Builder {
    pub fn add(&mut self, pager: &mut Pager, key: &[u8], value: &[u8]) -> Result<()> {
        let cell = leaf_cell(pager, key, value)?;
        self.push(pager, 0, cell)
    }

    fn push(&mut self, pager: &mut Pager, level: usize, cell: Vec<u8>) -> Result<()> {
        if level == self.levels.len() {
            self.levels.push(Unfinished::default());
        }
        let needed = cell.len() + 2;
        if self.levels[level].size + needed > PAGE_SIZE {
            let above = self.write(pager, level)?;
            self.push(pager, level + 1, above)?;
        }
        let node = &mut self.levels[level];
        if node.cells.is_empty() {
            node.size = node_size(&[]);
        }
        node.size += needed;
        node.cells.push(cell);
        Ok(())
    }

    /// Writes the node of a level, and gives the cell that refers to it.
    fn write(&mut self, pager: &mut Pager, level: usize) -> Result<Vec<u8>> {
        let node = std::mem::take(&mut self.levels[level]);
        let kind = if level == 0 { KIND_LEAF } else { KIND_INNER };
        let cells: Vec<&[u8]> = node.cells.iter().map(Vec::as_slice).collect();
        let id = pager.add(build_node(kind, &cells))?;
        Ok(inner_cell(cell_key(cells[0]), id))
    }

    /// Gives the root.
    pub fn finish(mut self, pager: &mut Pager) -> Result<PageId> {
        let mut level = 0;
        while level < self.levels.len() {
            // No level is empty: each got a cell right after its last node.
            let above = self.write(pager, level)?;
            level += 1;
            if level == self.levels.len() {
                return Ok(get_u32(&above, above.len() - 4));
            }
            self.push(pager, level, above)?;
        }
        Ok(NONE)
    }
}

/// Calls `visit` with every page of a tree. It says whether to go on with the
/// pages below or behind it.
pub fn visit_pages(
    pager: &mut Pager,
    id: PageId,
    visit: &mut dyn FnMut(PageId) -> Result<bool>,
) -> Result<()> {
    if id == NONE || !visit(id)? {
        return Ok(());
    }
    let node = Node::read(pager, id)?;
    for i in 0..node.count() {
        if !node.is_leaf() {
            visit_pages(pager, node.child(i), visit)?;
            continue;
        }
        let mut next = overflow_of(&node, i);
        while next != NONE && visit(next)? {
            next = read_overflow(pager, next)?.1;
        }
    }
    Ok(())
}

fn node_size(cells: &[&[u8]]) -> usize {
    let content: usize = cells.iter().map(|c| c.len()).sum();
    POSITIONS_AT + 2 * (cells.len() + 1) + content
}

fn build_node(kind: u8, cells: &[&[u8]]) -> Page {
    let mut page = new_page(kind, cells.len());
    let mut end = POSITIONS_AT + 2 * (cells.len() + 1);
    for (i, cell) in cells.iter().enumerate() {
        put_u16(&mut page, POSITIONS_AT + i * 2, end);
        page[end..end + cell.len()].copy_from_slice(cell);
        end += cell.len();
    }
    put_u16(&mut page, POSITIONS_AT + cells.len() * 2, end);
    page
}

fn inner_cell(key: &[u8], child: PageId) -> Vec<u8> {
    let mut cell = key_prefix(key);
    cell.extend(child.to_le_bytes());
    cell
}

fn leaf_cell(pager: &mut Pager, key: &[u8], value: &[u8]) -> Result<Vec<u8>> {
    let len = u32::try_from(value.len())
        .map_err(|_| Error::Query("one row cannot be over 4 GB".into()))?;
    let mut cell = key_prefix(key);
    cell.extend(len.to_le_bytes());
    if is_inline(key.len(), value.len()) {
        cell.extend(value);
    } else {
        cell.extend(write_overflow(pager, value)?.to_le_bytes());
    }
    Ok(cell)
}

fn key_prefix(key: &[u8]) -> Vec<u8> {
    let mut cell = (key.len() as u16).to_le_bytes().to_vec(); // at most MAX_KEY
    cell.extend(key);
    cell
}

fn is_inline(key_len: usize, value_len: usize) -> bool {
    key_len + value_len <= MAX_INLINE
}

// ---- large values ----

/// Written back to front, so each page knows the number of the next one.
fn write_overflow(pager: &mut Pager, value: &[u8]) -> Result<PageId> {
    let mut next = NONE;
    for part in value.chunks(OVERFLOW_DATA).rev() {
        let mut page = new_page(KIND_OVERFLOW, 0);
        put_u32(&mut page, 8, next);
        page[OVERFLOW_DATA_AT..OVERFLOW_DATA_AT + part.len()].copy_from_slice(part);
        next = pager.add(page)?;
    }
    Ok(next)
}

fn read_overflow(pager: &mut Pager, id: PageId) -> Result<(Arc<Page>, PageId)> {
    let page = pager.read(id)?;
    if page[4] != KIND_OVERFLOW {
        return Err(Error::Corrupt(format!("page {id} is not an overflow page")));
    }
    let next = get_u32(&*page, 8);
    Ok((page, next))
}

fn read_value<'a>(pager: &mut Pager, node: &'a Node, i: usize) -> Result<Cow<'a, [u8]>> {
    let rest = node.rest(i);
    let len = get_u32(rest, 0) as usize;
    if is_inline(node.key(i).len(), len) {
        return Ok(Cow::Borrowed(&rest[4..]));
    }
    let mut value = Vec::new();
    let mut next = get_u32(rest, 4);
    while value.len() < len {
        let (page, after) = read_overflow(pager, next)?;
        let part = (len - value.len()).min(OVERFLOW_DATA);
        value.extend(&page[OVERFLOW_DATA_AT..OVERFLOW_DATA_AT + part]);
        next = after;
    }
    Ok(Cow::Owned(value))
}

/// The first overflow page of a value, or `NONE` if it is in the leaf.
fn overflow_of(node: &Node, i: usize) -> PageId {
    let rest = node.rest(i);
    if is_inline(node.key(i).len(), get_u32(rest, 0) as usize) {
        return NONE;
    }
    get_u32(rest, 4)
}

fn release_overflow(pager: &mut Pager, node: &Node, i: usize) -> Result<()> {
    let mut next = overflow_of(node, i);
    while next != NONE {
        let (_, after) = read_overflow(pager, next)?;
        pager.release(next);
        next = after;
    }
    Ok(())
}

// ---- estimates ----
//
// The planner needs rough row counts. Looking at one path from the root gives
// them almost for free, so no statistics have to be stored or kept up to date.

/// Roughly how many entries the tree has; exact for a single leaf.
pub fn estimate_count(pager: &mut Pager, root: PageId) -> Result<f64> {
    if root == NONE {
        return Ok(0.0);
    }
    let mut node = Node::read(pager, root)?;
    let mut count = node.count() as f64;
    while !node.is_leaf() {
        node = Node::read(pager, node.child(node.count() / 2))?;
        count *= node.count() as f64;
    }
    Ok(count)
}

/// Roughly which part of the entries lies from `from` up to `to`, from 0 to 1.
pub fn estimate_part(pager: &mut Pager, root: PageId, from: &[u8], to: &[u8]) -> Result<f64> {
    let (mut id, mut width) = (root, 1.0);
    // One path as long as both are in the same place.
    while id != NONE {
        let node = Node::read(pager, id)?;
        width /= node.count() as f64;
        if node.is_leaf() {
            let place = |key| {
                let (Ok(i) | Err(i)) = node.search(key);
                i as f64
            };
            return Ok((place(to) - place(from)).max(0.0) * width);
        }
        let (i, j) = (node.child_index(from), node.child_index(to));
        if i != j {
            let start = estimate_position(pager, node.child(i), from)?;
            let end = estimate_position(pager, node.child(j), to)?;
            return Ok((j as f64 + end - i as f64 - start).max(0.0) * width);
        }
        id = node.child(i);
    }
    Ok(0.0)
}

/// Roughly which part of the entries comes before `key`, from 0 to 1.
fn estimate_position(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<f64> {
    let (mut position, mut width) = (0.0, 1.0);
    let mut id = root;
    while id != NONE {
        let node = Node::read(pager, id)?;
        width /= node.count() as f64;
        if node.is_leaf() {
            let (Ok(i) | Err(i)) = node.search(key);
            return Ok(position + i as f64 * width);
        }
        let i = node.child_index(key);
        position += i as f64 * width;
        id = node.child(i);
    }
    Ok(position)
}

/// The key found about `position` (from 0 to below 1) of the way through.
pub fn key_near(pager: &mut Pager, root: PageId, mut position: f64) -> Result<Option<Vec<u8>>> {
    let mut id = root;
    while id != NONE {
        let node = Node::read(pager, id)?;
        position *= node.count() as f64;
        let i = (position as usize).min(node.count() - 1);
        if node.is_leaf() {
            return Ok(Some(node.key(i).to_vec()));
        }
        position -= i as f64;
        id = node.child(i);
    }
    Ok(None)
}

// ---- reading in order ----

/// Walks the entries in key order. The tree must not change meanwhile.
pub struct Cursor {
    /// The path from the root to the current leaf, each with the next position.
    path: Vec<(Node, usize)>,
}

impl Cursor {
    /// Starts at the first key that is not smaller than `key`.
    pub fn seek(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<Cursor> {
        let mut path = Vec::new();
        let mut id = root;
        while id != NONE {
            let node = Node::read(pager, id)?;
            if node.is_leaf() {
                let (Ok(i) | Err(i)) = node.search(key);
                path.push((node, i));
                break;
            }
            let i = node.child_index(key);
            id = node.child(i);
            path.push((node, i + 1));
        }
        Ok(Cursor { path })
    }

    /// Returns the next key and value.
    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        self.next_with(pager, |key, value| Ok((key.to_vec(), value.to_vec())))
    }

    /// The same, but lends the key and value out instead of copying them.
    pub fn next_with<T>(
        &mut self,
        pager: &mut Pager,
        read: impl FnOnce(&[u8], &[u8]) -> Result<T>,
    ) -> Result<Option<T>> {
        while let Some((node, position)) = self.path.last_mut() {
            let i = *position;
            if i == node.count() {
                self.path.pop();
                continue;
            }
            *position += 1;
            if node.is_leaf() {
                let value = read_value(pager, node, i)?;
                return read(node.key(i), &value).map(Some);
            }
            let child = Node::read(pager, node.child(i))?;
            self.path.push((child, 0));
        }
        Ok(None)
    }

    /// Goes one entry back and returns its key.
    pub fn previous(&mut self, pager: &mut Pager) -> Result<Option<Vec<u8>>> {
        while let Some((node, position)) = self.path.last_mut() {
            if node.is_leaf() {
                if *position > 0 {
                    *position -= 1;
                    return Ok(Some(node.key(*position).to_vec()));
                }
                self.path.pop();
                continue;
            }
            // The child at `position - 1` is done; the one before it is next.
            if *position <= 1 {
                self.path.pop();
                continue;
            }
            *position -= 1;
            let mut id = node.child(*position - 1);
            loop {
                let node = Node::read(pager, id)?;
                let count = node.count();
                let is_leaf = node.is_leaf();
                id = if is_leaf { NONE } else { node.child(count - 1) };
                self.path.push((node, count));
                if is_leaf {
                    break;
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io;
    use std::sync::Mutex;

    use super::*;
    use crate::disk::Disk;

    #[derive(Default)]
    struct MemoryDisk(Mutex<Vec<u8>>);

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

    fn pager(cache_pages: usize) -> Pager {
        Pager::open(Box::new(MemoryDisk::default()), cache_pages).unwrap()
    }

    fn entries(pager: &mut Pager, root: PageId, from: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut cursor = Cursor::seek(pager, root, from).unwrap();
        let mut found = Vec::new();
        while let Some(entry) = cursor.next(pager).unwrap() {
            found.push(entry);
        }
        found
    }

    fn pages_in_tree(pager: &mut Pager, id: PageId) -> usize {
        if id == NONE {
            return 0;
        }
        let node = Node::read(pager, id).unwrap();
        let below = (0..node.count()).map(|i| {
            if !node.is_leaf() {
                return pages_in_tree(pager, node.child(i));
            }
            let len = get_u32(node.rest(i), 0) as usize;
            if is_inline(node.key(i).len(), len) {
                0
            } else {
                len.div_ceil(OVERFLOW_DATA)
            }
        });
        1 + below.sum::<usize>()
    }

    /// Compares the tree with the standard library's map through thousands of
    /// random inserts, deletes, undone statements, commits and rollbacks.
    #[test]
    fn behaves_like_a_sorted_map() {
        let mut seed = 42_u64;
        let mut random = move |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % limit as u64) as usize
        };
        let mut pager = pager(16); // tiny, so pages are evicted all the time
        let (mut root, mut saved_root) = (NONE, NONE);
        let mut map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
        let mut saved_map = map.clone();
        // Where the current statement began.
        let (mut undo_root, mut undo_map) = (root, map.clone());

        for step in 0..20_000 {
            // Grow for a while, then shrink, sometimes down to nothing.
            let deletes = if step / 2500 % 2 == 0 { 3 } else { 8 };
            if random(10) < deletes {
                let from = vec![random(256) as u8];
                let key = match map.range(from..).next() {
                    Some((key, _)) if random(10) > 0 => key.clone(),
                    _ => vec![random(256) as u8; 2],
                };
                let found = delete(&mut pager, &mut root, &key).unwrap();
                assert_eq!(found, map.remove(&key).is_some());
                continue;
            }
            let key_len = if random(4) == 0 {
                random(MAX_KEY + 1)
            } else {
                2
            };
            let key: Vec<u8> = (0..key_len).map(|_| random(256) as u8).collect();
            let value_len = match random(20) {
                0 => random(20_000),
                1..5 => random(1100),
                _ => random(20),
            };
            let value = vec![step as u8; value_len];
            insert(&mut pager, &mut root, &key, &value).unwrap();
            map.insert(key, value);

            match random(60) {
                0 => {
                    pager.commit(root).unwrap();
                    (saved_root, saved_map) = (root, map.clone());
                }
                1 => {
                    pager.rollback();
                    (root, map) = (saved_root, saved_map.clone());
                }
                2..6 => {
                    pager.undo_statement();
                    (root, map) = (undo_root, undo_map.clone());
                }
                6..16 => pager.finish_statement(),
                _ => continue,
            }
            (undo_root, undo_map) = (root, map.clone());
            if random(10) == 0 {
                let from = vec![random(256) as u8];
                let wanted = map.range(from.clone()..);
                let wanted: Vec<_> = wanted.map(|(k, v)| (k.clone(), v.clone())).collect();
                assert_eq!(entries(&mut pager, root, &from), wanted, "step {step}");
                let mut cursor = Cursor::seek(&mut pager, root, &from).unwrap();
                for (key, _) in map.range(..from).rev() {
                    assert_eq!(cursor.previous(&mut pager).unwrap().as_ref(), Some(key));
                }
                assert_eq!(cursor.previous(&mut pager).unwrap(), None);
                // No page may be lost or used twice.
                let used = pages_in_tree(&mut pager, root);
                assert_eq!(used + pager.spare_pages(), pager.page_count());
            }
        }
        for (key, value) in &map {
            assert_eq!(get(&mut pager, root, key).unwrap().as_ref(), Some(value));
        }
        assert_eq!(get(&mut pager, root, b"not there").unwrap(), None);
        for key in map.keys() {
            assert!(delete(&mut pager, &mut root, key).unwrap());
        }
        assert_eq!(root, NONE);
        assert_eq!(pager.spare_pages(), pager.page_count());
    }

    /// Long keys give a tree of many levels, so inner nodes merge often too.
    #[test]
    fn deep_trees_stay_searchable() {
        let mut seed = 5_u64;
        let mut random = move |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        let mut pager = pager(1000);
        let mut root = NONE;
        let mut map = BTreeMap::new();
        let long_key = |n: u64| {
            let mut key = n.to_be_bytes().to_vec();
            key.resize(MAX_KEY, 0);
            key
        };
        for round in 0..300 {
            // Empty one stretch of keys, then put a few back into it.
            let start = random(2000);
            for n in start..start + random(400) {
                let found = delete(&mut pager, &mut root, &long_key(n)).unwrap();
                assert_eq!(found, map.remove(&n).is_some(), "round {round}, key {n}");
            }
            for _ in 0..random(150) {
                let n = if random(2) == 0 {
                    random(2400)
                } else {
                    start + random(400)
                };
                insert(&mut pager, &mut root, &long_key(n), &[]).unwrap();
                map.insert(n, ());
            }
            for n in 0..2400 {
                let found = get(&mut pager, root, &long_key(n)).unwrap().is_some();
                assert_eq!(found, map.contains_key(&n), "round {round}, key {n}");
            }
            pager.commit(root).unwrap();
        }
    }

    #[test]
    fn a_tree_shrinks_when_most_entries_are_deleted() {
        let mut pager = pager(1000);
        let mut root = NONE;
        for i in 0..10_000_u64 {
            insert(&mut pager, &mut root, &i.to_be_bytes(), &[7; 50]).unwrap();
        }
        for i in (0..10_000_u64).filter(|i| i % 20 != 0) {
            assert!(delete(&mut pager, &mut root, &i.to_be_bytes()).unwrap());
        }
        // 500 entries are left, which need at least 9 pages.
        let pages = pages_in_tree(&mut pager, root);
        assert!(pages < 30, "{pages}");
    }

    #[test]
    fn ordered_keys_fill_their_pages() {
        let mut pager = pager(1000);
        let mut root = NONE;
        for i in 0..10_000_u64 {
            insert(&mut pager, &mut root, &i.to_be_bytes(), &[7; 50]).unwrap();
        }
        // 10000 cells of 66 bytes (with position) need at least 162 leaves.
        assert!(pages_in_tree(&mut pager, root) < 170);
    }

    #[test]
    fn estimates_are_close() {
        let mut pager = pager(1000);
        let mut root = NONE;
        assert_eq!(estimate_count(&mut pager, root).unwrap(), 0.0);
        for i in 0..100_000_u64 {
            let key = (i * 7919 % 100_000).to_be_bytes(); // shuffled
            insert(&mut pager, &mut root, &key, &[]).unwrap();
        }
        let count = estimate_count(&mut pager, root).unwrap();
        assert!((60_000.0..170_000.0).contains(&count), "{count}");
        let key = 25_000_u64.to_be_bytes();
        let position = estimate_position(&mut pager, root, &key).unwrap();
        assert!((0.2..0.3).contains(&position), "{position}");
        let key = key_near(&mut pager, root, 0.75).unwrap().unwrap();
        let key = u64::from_be_bytes(key.try_into().unwrap());
        assert!((70_000..80_000).contains(&key), "{key}");
    }

    #[test]
    fn replaced_pages_are_used_again() {
        let mut pager = pager(1000);
        let mut root = NONE;
        for i in 0..1000_u64 {
            insert(&mut pager, &mut root, b"key", &i.to_be_bytes()).unwrap();
            pager.commit(root).unwrap();
        }
        assert!(pager.page_count() < 10, "{} pages", pager.page_count());
    }
}
