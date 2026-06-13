//! The buffer pool — a fixed set of in-memory frames over the [`DiskManager`].
//!
//! Pages are fetched into frames and **pinned** while in use (via [`PageGuard`],
//! which unpins on drop). When no free frame exists, a victim is chosen by the
//! **Clock / Second-Chance** policy among unpinned frames; a dirty victim is
//! written back before reuse.
//!
//! Concurrency model (Phase 1a): the pool's bookkeeping is guarded by one mutex;
//! page *contents* live behind a per-frame `RwLock` (the page latch). Lock order
//! is always `inner` → frame latch → disk, so there is no deadlock. This favors
//! correctness and clarity over maximum parallelism; it can be sharded later.

use crate::disk::DiskManager;
use crate::error::{DbError, Result};
use crate::page::{Page, PageId};
use parking_lot::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::collections::HashMap;
use std::sync::Arc;

/// A fixed-size pool of page frames backed by a [`DiskManager`].
pub struct BufferPool {
    /// Page contents, one `RwLock` (latch) per frame. Indexed by frame id.
    frames: Vec<Arc<RwLock<Page>>>,
    /// Bookkeeping (page table, frame states, free list, clock hand).
    inner: Mutex<Inner>,
    /// The backing store, behind its own lock (allocation needs `&mut`).
    disk: Mutex<DiskManager>,
}

struct Inner {
    page_table: HashMap<PageId, usize>,
    states: Vec<FrameState>,
    free: Vec<usize>,
    clock_hand: usize,
}

#[derive(Clone, Copy)]
struct FrameState {
    page_id: Option<PageId>,
    pin_count: u32,
    dirty: bool,
    ref_bit: bool,
}

impl FrameState {
    const EMPTY: FrameState = FrameState {
        page_id: None,
        pin_count: 0,
        dirty: false,
        ref_bit: false,
    };
}

impl BufferPool {
    /// Create a pool of `pool_size` frames over `disk`.
    pub fn new(disk: DiskManager, pool_size: usize) -> Arc<Self> {
        assert!(pool_size > 0, "pool_size must be > 0");
        let frames = (0..pool_size)
            .map(|_| Arc::new(RwLock::new(Page::zeroed())))
            .collect();
        let inner = Inner {
            page_table: HashMap::new(),
            states: vec![FrameState::EMPTY; pool_size],
            free: (0..pool_size).rev().collect(),
            clock_hand: 0,
        };
        Arc::new(BufferPool {
            frames,
            inner: Mutex::new(inner),
            disk: Mutex::new(disk),
        })
    }

    /// Allocate a brand-new page on disk and fetch it (pinned).
    pub fn new_page(self: &Arc<Self>) -> Result<PageGuard> {
        let pid = self.disk.lock().allocate_page()?;
        self.fetch_page(pid)
    }

    /// Fetch a page by id, pinning it. Loads from disk on a miss, evicting a
    /// victim if necessary.
    pub fn fetch_page(self: &Arc<Self>, pid: PageId) -> Result<PageGuard> {
        let mut inner = self.inner.lock();

        if let Some(&idx) = inner.page_table.get(&pid) {
            inner.states[idx].pin_count += 1;
            inner.states[idx].ref_bit = true;
            return Ok(self.make_guard(idx, pid));
        }

        // Miss: get a frame, load the page into it.
        let idx = self.acquire_frame(&mut inner)?;
        {
            let mut page = self.frames[idx].write();
            self.disk.lock().read_page(pid, &mut page)?;
        }
        inner.page_table.insert(pid, idx);
        inner.states[idx] = FrameState {
            page_id: Some(pid),
            pin_count: 1,
            dirty: false,
            ref_bit: true,
        };
        Ok(self.make_guard(idx, pid))
    }

    /// Write a single page back to disk if dirty (does not fsync).
    pub fn flush_page(&self, pid: PageId) -> Result<()> {
        let mut inner = self.inner.lock();
        if let Some(&idx) = inner.page_table.get(&pid) {
            if inner.states[idx].dirty {
                let page = self.frames[idx].read();
                self.disk.lock().write_page(pid, &page)?;
                inner.states[idx].dirty = false;
            }
        }
        Ok(())
    }

    /// Write all dirty pages back to disk (does not fsync).
    pub fn flush_all(&self) -> Result<()> {
        let mut inner = self.inner.lock();
        let dirties: Vec<(usize, PageId)> = inner
            .states
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match (s.page_id, s.dirty) {
                (Some(p), true) => Some((i, p)),
                _ => None,
            })
            .collect();
        for (idx, pid) in dirties {
            let page = self.frames[idx].read();
            self.disk.lock().write_page(pid, &page)?;
            inner.states[idx].dirty = false;
        }
        Ok(())
    }

    /// Flush everything and fsync to stable storage.
    pub fn flush_all_and_sync(&self) -> Result<()> {
        self.flush_all()?;
        self.disk.lock().sync()
    }

    // --- internals ---------------------------------------------------------

    fn make_guard(self: &Arc<Self>, idx: usize, pid: PageId) -> PageGuard {
        PageGuard {
            pool: Arc::clone(self),
            frame: Arc::clone(&self.frames[idx]),
            pid,
            dirty: false,
        }
    }

    /// Find a frame to use: a free one, or a Clock-evicted unpinned victim.
    fn acquire_frame(&self, inner: &mut Inner) -> Result<usize> {
        if let Some(idx) = inner.free.pop() {
            return Ok(idx);
        }

        let n = inner.states.len();
        let mut scanned = 0;
        loop {
            let idx = inner.clock_hand;
            inner.clock_hand = (inner.clock_hand + 1) % n;
            let st = inner.states[idx];

            if st.pin_count == 0 {
                if st.ref_bit {
                    inner.states[idx].ref_bit = false;
                } else {
                    // Evict this frame.
                    if let Some(old_pid) = st.page_id {
                        if st.dirty {
                            let page = self.frames[idx].read();
                            self.disk.lock().write_page(old_pid, &page)?;
                        }
                        inner.page_table.remove(&old_pid);
                    }
                    inner.states[idx] = FrameState::EMPTY;
                    return Ok(idx);
                }
            }

            scanned += 1;
            if scanned > 2 * n {
                // A full clock revolution cleared all ref bits and still found
                // nothing evictable: every frame is pinned.
                return Err(DbError::BufferPoolExhausted);
            }
        }
    }

    fn unpin(&self, pid: PageId, dirty: bool) {
        let mut inner = self.inner.lock();
        if let Some(&idx) = inner.page_table.get(&pid) {
            let st = &mut inner.states[idx];
            if st.pin_count > 0 {
                st.pin_count -= 1;
            }
            if dirty {
                st.dirty = true;
            }
        }
    }

    #[cfg(test)]
    fn pin_count_of(&self, pid: PageId) -> u32 {
        let inner = self.inner.lock();
        inner
            .page_table
            .get(&pid)
            .map(|&i| inner.states[i].pin_count)
            .unwrap_or(0)
    }
}

/// A pinned handle to a buffered page. Unpins (and marks dirty if written) on
/// drop. Access page bytes via [`PageGuard::read`] / [`PageGuard::write`].
pub struct PageGuard {
    pool: Arc<BufferPool>,
    frame: Arc<RwLock<Page>>,
    pid: PageId,
    dirty: bool,
}

impl PageGuard {
    /// The id of the page this guard pins.
    pub fn page_id(&self) -> PageId {
        self.pid
    }

    /// Acquire a shared read latch on the page contents.
    pub fn read(&self) -> RwLockReadGuard<'_, Page> {
        self.frame.read()
    }

    /// Acquire an exclusive write latch on the page contents, marking it dirty
    /// so it will be written back on eviction/flush.
    pub fn write(&mut self) -> RwLockWriteGuard<'_, Page> {
        self.dirty = true;
        self.frame.write()
    }
}

impl Drop for PageGuard {
    fn drop(&mut self) {
        self.pool.unpin(self.pid, self.dirty);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempPath(std::path::PathBuf);

    impl TempPath {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let mut p = std::env::temp_dir();
            p.push(format!(
                "barreldb-bp-{}-{}.db",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&p);
            TempPath(p)
        }
    }

    impl Drop for TempPath {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn pool(path: &std::path::Path, size: usize) -> Arc<BufferPool> {
        BufferPool::new(DiskManager::open(path).unwrap(), size)
    }

    #[test]
    fn write_then_flush_persists_across_reopen() {
        let tp = TempPath::new();
        let pid;
        {
            let bp = pool(&tp.0, 4);
            let mut g = bp.new_page().unwrap();
            pid = g.page_id();
            g.write().as_mut_slice()[0] = 0xEE;
            drop(g);
            bp.flush_all_and_sync().unwrap();
        }
        let bp = pool(&tp.0, 4);
        let g = bp.fetch_page(pid).unwrap();
        assert_eq!(g.read().as_slice()[0], 0xEE);
    }

    #[test]
    fn pin_counts_track_outstanding_guards() {
        let tp = TempPath::new();
        let bp = pool(&tp.0, 4);
        let g1 = bp.new_page().unwrap();
        let pid = g1.page_id();
        let g2 = bp.fetch_page(pid).unwrap();
        assert_eq!(bp.pin_count_of(pid), 2);
        drop(g2);
        assert_eq!(bp.pin_count_of(pid), 1);
        drop(g1);
        assert_eq!(bp.pin_count_of(pid), 0);
    }

    #[test]
    fn eviction_writes_back_dirty_victim() {
        let tp = TempPath::new();
        let bp = pool(&tp.0, 1); // single frame forces eviction
        let mut a = bp.new_page().unwrap();
        let pa = a.page_id();
        a.write().as_mut_slice()[0] = 0xAA;
        drop(a); // unpinned, dirty, still resident

        let mut b = bp.new_page().unwrap();
        let pb = b.page_id();
        b.write().as_mut_slice()[0] = 0xBB;
        drop(b);
        assert_ne!(pa, pb);

        // Re-fetching A must reload it from disk with its written byte intact.
        let a2 = bp.fetch_page(pa).unwrap();
        assert_eq!(a2.read().as_slice()[0], 0xAA);
    }

    #[test]
    fn exhausted_pool_errors_when_all_frames_pinned() {
        let tp = TempPath::new();
        let bp = pool(&tp.0, 1);
        let _pinned = bp.new_page().unwrap(); // holds the only frame
        assert!(matches!(bp.new_page(), Err(DbError::BufferPoolExhausted)));
    }
}
