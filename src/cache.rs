//! Keeps recently used pages in memory, for all threads together.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::pager::{Page, PageId};

/// The pages are divided among this many parts with a lock each, so that
/// threads seldom wait for each other.
const PARTS: usize = 16;

pub struct Cache {
    parts: Vec<Mutex<Part>>,
    /// Pages per part.
    capacity: usize,
}

#[derive(Default)]
struct Part {
    frames: HashMap<PageId, Frame>,
    /// Eviction order; holds every key of `frames` exactly once.
    queue: VecDeque<PageId>,
}

struct Frame {
    page: Arc<Page>,
    /// Read since the evictor last passed by.
    used: bool,
}

impl Cache {
    pub fn new(pages: usize) -> Cache {
        let parts = pages.clamp(1, PARTS);
        Cache {
            parts: (0..parts).map(|_| Mutex::default()).collect(),
            capacity: pages.div_ceil(parts).max(1),
        }
    }

    fn part(&self, id: PageId) -> MutexGuard<'_, Part> {
        let part = &self.parts[id as usize % self.parts.len()];
        // Nothing below can panic halfway through a change.
        part.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, id: PageId) -> Option<Arc<Page>> {
        let mut part = self.part(id);
        let frame = part.frames.get_mut(&id)?;
        frame.used = true;
        Some(frame.page.clone())
    }

    /// Stores the content that a page has from now on.
    pub fn put(&self, id: PageId, page: Arc<Page>) {
        let mut part = self.part(id);
        let used = false;
        if part.frames.insert(id, Frame { page, used }).is_none() {
            part.queue.push_back(id);
        }
        while part.frames.len() > self.capacity {
            part.evict_one();
        }
    }
}

impl Part {
    /// "Second chance": a page used since the last visit goes to the back of
    /// the queue, the first unused one leaves.
    fn evict_one(&mut self) {
        while let Some(id) = self.queue.pop_front() {
            match self.frames.get_mut(&id) {
                Some(frame) if frame.used => {
                    frame.used = false;
                    self.queue.push_back(id);
                }
                _ => {
                    self.frames.remove(&id);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::PAGE_SIZE;

    #[test]
    fn keeps_what_is_used_and_forgets_the_rest() {
        let cache = Cache::new(160);
        let page = |n: u32| Arc::new([n as u8; PAGE_SIZE]);
        for id in 0..1000 {
            cache.put(id, page(id));
            assert_eq!(cache.get(7).is_some(), id >= 7, "{id}");
        }
        let kept = (0..1000).filter(|id| cache.get(*id).is_some()).count();
        assert_eq!(kept, 160);
        cache.put(7, page(9));
        assert_eq!(cache.get(7).unwrap()[0], 9);
    }
}
