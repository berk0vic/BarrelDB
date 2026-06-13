//! ARIES crash recovery over a write-ahead log.
//!
//! [`RecoverableStore`] ties the [`DiskManager`](crate::disk::DiskManager) and
//! [`Wal`] together into a transactional, crash-safe page store. It follows the
//! classic ARIES protocol:
//!
//! 1. **Analysis** — scan the log to classify each transaction as a *winner*
//!    (has a `Commit`) or *loser*, and find each one's last LSN.
//! 2. **Redo (repeat history)** — replay every `Update`/`Clr` after-image, made
//!    idempotent by the **per-page LSN** stored in bytes `0..8` of every page:
//!    a record is applied only if `page_lsn < record_lsn`.
//! 3. **Undo** — roll back losers in reverse-LSN order, writing a **CLR**
//!    (compensation log record) for each undone update so that progress survives
//!    a crash *during* recovery (CLRs are redo-only; their `undo_next` skips
//!    already-undone work).
//!
//! The buffer model here is **no-force / steal**: committing flushes only the
//! log, not data pages (durability comes from redo), and a dirty uncommitted
//! page may reach disk early (atomicity comes from undo). Both directions are
//! exercised by the tests, including a deterministic harness that truncates the
//! log at every frame boundary and asserts the invariants hold.

use crate::disk::DiskManager;
use crate::error::Result;
use crate::page::{Page, PageId, PAGE_SIZE};
use crate::wal::{LogRecord, Lsn, Wal, NULL_LSN};
use std::collections::{BinaryHeap, HashMap};
use std::path::Path;

/// Number of leading bytes in every page reserved for its page-LSN.
const PAGE_LSN_BYTES: usize = 8;

fn read_page_lsn(p: &Page) -> Lsn {
    Lsn::from_le_bytes(p.as_slice()[..PAGE_LSN_BYTES].try_into().unwrap())
}

fn write_page_lsn(p: &mut Page, lsn: Lsn) {
    p.as_mut_slice()[..PAGE_LSN_BYTES].copy_from_slice(&lsn.to_le_bytes());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TxnStatus {
    Winner,
    Loser,
}

/// A transactional, crash-recoverable page store.
pub struct RecoverableStore {
    disk: DiskManager,
    wal: Wal,
    /// In-memory page images (no-force buffer). Page id → contents.
    cache: HashMap<u64, Page>,
    /// Active transactions → their last LSN.
    txns: HashMap<u64, Lsn>,
    next_txn: u64,
}

impl RecoverableStore {
    /// Open (or create) the database file and its log. Does not run recovery;
    /// call [`RecoverableStore::recover`] after opening an existing database.
    pub fn open(db_path: impl AsRef<Path>, log_path: impl AsRef<Path>) -> Result<Self> {
        Ok(RecoverableStore {
            disk: DiskManager::open(db_path)?,
            wal: Wal::open(log_path)?,
            cache: HashMap::new(),
            txns: HashMap::new(),
            next_txn: 1,
        })
    }

    /// Allocate a fresh data page and return its id.
    pub fn allocate(&mut self) -> Result<u64> {
        Ok(self.disk.allocate_page()?.0)
    }

    /// Force the log to stable storage.
    pub fn flush_log(&mut self) -> Result<()> {
        self.wal.flush()
    }

    /// Begin a transaction, returning its id.
    pub fn begin(&mut self) -> Result<u64> {
        let txn = self.next_txn;
        self.next_txn += 1;
        let lsn = self.wal.append(&LogRecord::Begin { txn })?;
        self.txns.insert(txn, lsn);
        Ok(txn)
    }

    /// Apply a byte-range update to a page within a transaction, logging it
    /// (write-ahead) before mutating the page image. `offset` must lie within the
    /// page's data region (after the reserved page-LSN header).
    pub fn update(&mut self, txn: u64, page_id: u64, offset: u32, after: &[u8]) -> Result<()> {
        let o = offset as usize;
        assert!(o >= PAGE_LSN_BYTES, "offset overlaps page-LSN header");
        assert!(o + after.len() <= PAGE_SIZE, "update exceeds page bounds");

        let prev = self.txns.get(&txn).copied().unwrap_or(NULL_LSN);
        let before = {
            let p = self.load(page_id)?;
            p.as_slice()[o..o + after.len()].to_vec()
        };
        let lsn = self.wal.append(&LogRecord::Update {
            txn,
            prev_lsn: prev,
            page_id,
            offset,
            before,
            after: after.to_vec(),
        })?;
        self.txns.insert(txn, lsn);

        let p = self.load(page_id)?;
        p.as_mut_slice()[o..o + after.len()].copy_from_slice(after);
        write_page_lsn(p, lsn);
        Ok(())
    }

    /// Commit a transaction: log the commit and **force the log** (the durability
    /// point), then mark it complete.
    pub fn commit(&mut self, txn: u64) -> Result<()> {
        let lsn = self.wal.append(&LogRecord::Commit { txn })?;
        self.txns.insert(txn, lsn);
        self.wal.flush()?;
        self.wal.append(&LogRecord::End { txn })?;
        self.txns.remove(&txn);
        Ok(())
    }

    /// Abort a transaction, rolling back all its updates (writing CLRs).
    pub fn abort(&mut self, txn: u64) -> Result<()> {
        let last = self.txns.get(&txn).copied().unwrap_or(NULL_LSN);
        let mut heap = BinaryHeap::new();
        if last != NULL_LSN {
            heap.push(last);
        }
        self.undo(&mut heap)
    }

    /// Run ARIES recovery: analysis → redo → undo, then persist the result.
    pub fn recover(&mut self) -> Result<()> {
        let recs = self.wal.replay()?;

        // --- Analysis ---
        let mut status: HashMap<u64, TxnStatus> = HashMap::new();
        let mut last_lsn: HashMap<u64, Lsn> = HashMap::new();
        let mut max_txn = 0u64;
        for (lsn, rec) in &recs {
            match rec {
                LogRecord::Begin { txn } => {
                    status.insert(*txn, TxnStatus::Loser);
                    last_lsn.insert(*txn, *lsn);
                    max_txn = max_txn.max(*txn);
                }
                LogRecord::Update { txn, .. } | LogRecord::Clr { txn, .. } => {
                    status.entry(*txn).or_insert(TxnStatus::Loser);
                    last_lsn.insert(*txn, *lsn);
                    max_txn = max_txn.max(*txn);
                }
                LogRecord::Commit { txn } => {
                    status.insert(*txn, TxnStatus::Winner);
                    last_lsn.insert(*txn, *lsn);
                }
                LogRecord::Abort { txn } => {
                    status.insert(*txn, TxnStatus::Loser);
                    last_lsn.insert(*txn, *lsn);
                }
                LogRecord::End { txn } => {
                    status.remove(txn);
                    last_lsn.remove(txn);
                }
                LogRecord::Checkpoint { .. } => {}
            }
        }
        self.next_txn = max_txn + 1;

        // --- Redo (repeat history) ---
        for (lsn, rec) in &recs {
            match rec {
                LogRecord::Update {
                    page_id,
                    offset,
                    after,
                    ..
                }
                | LogRecord::Clr {
                    page_id,
                    offset,
                    after,
                    ..
                } => self.redo(*lsn, *page_id, *offset, after)?,
                _ => {}
            }
        }

        // --- Undo (losers, reverse-LSN order) ---
        self.txns.clear();
        let mut heap: BinaryHeap<Lsn> = BinaryHeap::new();
        for (txn, st) in &status {
            if *st == TxnStatus::Loser {
                if let Some(&l) = last_lsn.get(txn) {
                    self.txns.insert(*txn, l);
                    heap.push(l);
                }
            }
        }
        self.undo(&mut heap)?;

        // Persist the recovered state.
        self.flush_all()
    }

    /// Read a page's current contents straight from disk (post-recovery view).
    pub fn read_disk_page(&self, page_id: u64) -> Result<Page> {
        let mut p = Page::zeroed();
        self.disk.read_page(PageId(page_id), &mut p)?;
        Ok(p)
    }

    /// Read a page's current (possibly uncommitted) contents from the buffer,
    /// loading from disk on a miss. Reflects this store's own in-progress writes
    /// (read-your-writes), which is what access methods need while scanning.
    pub fn get_page(&mut self, page_id: u64) -> Result<Page> {
        Ok(self.load(page_id)?.clone())
    }

    /// Number of pages currently in the database file (including meta page 0).
    pub fn page_count(&self) -> u64 {
        self.disk.page_count()
    }

    // --- internals ---------------------------------------------------------

    fn load(&mut self, page_id: u64) -> Result<&mut Page> {
        if !self.cache.contains_key(&page_id) {
            let mut p = Page::zeroed();
            self.disk.read_page(PageId(page_id), &mut p)?;
            self.cache.insert(page_id, p);
        }
        Ok(self.cache.get_mut(&page_id).unwrap())
    }

    fn redo(&mut self, lsn: Lsn, page_id: u64, offset: u32, after: &[u8]) -> Result<()> {
        let p = self.load(page_id)?;
        if read_page_lsn(p) < lsn {
            let o = offset as usize;
            p.as_mut_slice()[o..o + after.len()].copy_from_slice(after);
            write_page_lsn(p, lsn);
        }
        Ok(())
    }

    /// Drive the undo of every LSN in `heap` (max-first), following each record's
    /// predecessor. Writes CLRs and `End` records as transactions are unwound.
    fn undo(&mut self, heap: &mut BinaryHeap<Lsn>) -> Result<()> {
        while let Some(lsn) = heap.pop() {
            if lsn == NULL_LSN {
                continue;
            }
            let next = match self.wal.read_at(lsn)? {
                LogRecord::Update {
                    txn,
                    prev_lsn,
                    page_id,
                    offset,
                    before,
                    ..
                } => {
                    let chain_prev = self.txns.get(&txn).copied().unwrap_or(NULL_LSN);
                    let clr_lsn = self.wal.append(&LogRecord::Clr {
                        txn,
                        prev_lsn: chain_prev,
                        undo_next: prev_lsn,
                        page_id,
                        offset,
                        after: before.clone(),
                    })?;
                    self.txns.insert(txn, clr_lsn);
                    let o = offset as usize;
                    let p = self.load(page_id)?;
                    p.as_mut_slice()[o..o + before.len()].copy_from_slice(&before);
                    write_page_lsn(p, clr_lsn);
                    prev_lsn
                }
                LogRecord::Clr { undo_next, .. } => undo_next,
                LogRecord::Begin { txn } => {
                    self.wal.append(&LogRecord::End { txn })?;
                    self.txns.remove(&txn);
                    NULL_LSN
                }
                _ => NULL_LSN,
            };
            if next != NULL_LSN {
                heap.push(next);
            }
        }
        Ok(())
    }

    /// Flush all buffered pages to disk and fsync — a simple (sharp) checkpoint
    /// for clean shutdown. Recovery does not require it (durability comes from
    /// the log), but it bounds the work the next recovery must redo.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.flush_all()
    }

    fn flush_all(&mut self) -> Result<()> {
        for (pid, page) in &self.cache {
            self.disk.write_page(PageId(*pid), page)?;
        }
        self.disk.sync()?;
        self.wal.flush()
    }

    /// Test-only: steal a (possibly uncommitted) cached page to disk, simulating
    /// a dirty-page eviction by the buffer manager.
    #[cfg(test)]
    pub fn force_page_to_disk_for_test(&mut self, page_id: u64) -> Result<()> {
        // WAL rule: the page's log must be durable before the page is stolen.
        self.wal.flush()?;
        if let Some(p) = self.cache.get(&page_id) {
            self.disk.write_page(PageId(page_id), p)?;
            self.disk.sync()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal::Wal;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Temp db + log path pair, removed on drop.
    struct TempDb {
        db: std::path::PathBuf,
        log: std::path::PathBuf,
    }
    impl TempDb {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let id = N.fetch_add(1, Ordering::Relaxed);
            let mut db = std::env::temp_dir();
            db.push(format!("barreldb-rec-{}-{}.db", std::process::id(), id));
            let mut log = std::env::temp_dir();
            log.push(format!("barreldb-rec-{}-{}.log", std::process::id(), id));
            let _ = std::fs::remove_file(&db);
            let _ = std::fs::remove_file(&log);
            TempDb { db, log }
        }
        fn open(&self) -> RecoverableStore {
            RecoverableStore::open(&self.db, &self.log).unwrap()
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.db);
            let _ = std::fs::remove_file(&self.log);
        }
    }

    fn data(page: &Page, offset: usize, len: usize) -> Vec<u8> {
        page.as_slice()[offset..offset + len].to_vec()
    }

    #[test]
    fn committed_update_is_durable_after_crash_without_page_flush() {
        let t = TempDb::new();
        let p;
        {
            let mut s = t.open();
            p = s.allocate().unwrap();
            let tx = s.begin().unwrap();
            s.update(tx, p, 8, &[1, 2, 3, 4]).unwrap();
            s.commit(tx).unwrap();
            // crash: drop without flushing the (committed) page to disk
        }
        let mut s = t.open();
        s.recover().unwrap();
        assert_eq!(data(&s.read_disk_page(p).unwrap(), 8, 4), vec![1, 2, 3, 4]);
    }

    #[test]
    fn uncommitted_stolen_page_is_rolled_back() {
        let t = TempDb::new();
        let p;
        {
            let mut s = t.open();
            p = s.allocate().unwrap();
            let tx = s.begin().unwrap();
            s.update(tx, p, 8, &[7, 7, 7, 7]).unwrap();
            s.force_page_to_disk_for_test(p).unwrap(); // steal: dirty + uncommitted hits disk
                                                       // crash without commit
        }
        let mut s = t.open();
        s.recover().unwrap();
        assert_eq!(data(&s.read_disk_page(p).unwrap(), 8, 4), vec![0, 0, 0, 0]);
    }

    #[test]
    fn mixed_winner_durable_loser_rolled_back() {
        let t = TempDb::new();
        let (p1, p2);
        {
            let mut s = t.open();
            p1 = s.allocate().unwrap();
            p2 = s.allocate().unwrap();
            let t1 = s.begin().unwrap();
            s.update(t1, p1, 8, &[0xA, 0xA]).unwrap();
            s.commit(t1).unwrap();
            let t2 = s.begin().unwrap();
            s.update(t2, p2, 8, &[0xB, 0xB]).unwrap();
            s.force_page_to_disk_for_test(p2).unwrap();
            // t2 never commits; crash
        }
        let mut s = t.open();
        s.recover().unwrap();
        assert_eq!(data(&s.read_disk_page(p1).unwrap(), 8, 2), vec![0xA, 0xA]);
        assert_eq!(data(&s.read_disk_page(p2).unwrap(), 8, 2), vec![0, 0]);
    }

    #[test]
    fn recovery_is_idempotent_when_run_twice() {
        let t = TempDb::new();
        let (p1, p2);
        {
            let mut s = t.open();
            p1 = s.allocate().unwrap();
            p2 = s.allocate().unwrap();
            let t1 = s.begin().unwrap();
            s.update(t1, p1, 8, &[5, 5]).unwrap();
            s.commit(t1).unwrap();
            let t2 = s.begin().unwrap();
            s.update(t2, p2, 8, &[6, 6]).unwrap();
            s.force_page_to_disk_for_test(p2).unwrap();
        }
        let check = |s: &RecoverableStore| {
            assert_eq!(data(&s.read_disk_page(p1).unwrap(), 8, 2), vec![5, 5]);
            assert_eq!(data(&s.read_disk_page(p2).unwrap(), 8, 2), vec![0, 0]);
        };
        {
            let mut s = t.open();
            s.recover().unwrap();
            check(&s);
        }
        // A crash during/after recovery: re-running recovery must be a no-op.
        let mut s = t.open();
        s.recover().unwrap();
        check(&s);
    }

    #[test]
    fn explicit_abort_rolls_back_in_process() {
        let t = TempDb::new();
        let mut s = t.open();
        let p = s.allocate().unwrap();
        let tx = s.begin().unwrap();
        s.update(tx, p, 8, &[1, 1, 1]).unwrap();
        s.abort(tx).unwrap();
        s.flush_all().unwrap();
        assert_eq!(data(&s.read_disk_page(p).unwrap(), 8, 3), vec![0, 0, 0]);
    }

    /// Deterministic fault-injection harness: run a fixed workload, then for
    /// every truncation length of the resulting log (including torn frames),
    /// recover a fresh copy of the database and assert that exactly the
    /// transactions whose `Commit` survived the truncation are durable, and all
    /// others are fully rolled back.
    #[test]
    fn truncation_sweep_preserves_atomicity_and_durability() {
        let t = TempDb::new();
        const N_PAGES: u64 = 3;

        // Build the workload and capture the full log + fresh db image.
        {
            let mut s = t.open();
            for _ in 0..N_PAGES {
                s.allocate().unwrap();
            }
            s.flush_log().unwrap();
        }
        let initial_db = std::fs::read(&t.db).unwrap();
        {
            let mut s = t.open();
            let t1 = s.begin().unwrap();
            s.update(t1, 1, 8, &[0xA1]).unwrap();
            s.update(t1, 2, 8, &[0xA2]).unwrap();
            s.commit(t1).unwrap();
            let t2 = s.begin().unwrap();
            s.update(t2, 1, 9, &[0xB1]).unwrap();
            s.commit(t2).unwrap();
            let t3 = s.begin().unwrap();
            s.update(t3, 3, 8, &[0xC3]).unwrap(); // never commits
            s.flush_log().unwrap();
        }
        let full_log = std::fs::read(&t.log).unwrap();

        // Candidate truncation lengths: every frame boundary, plus a few
        // mid-frame cuts to exercise torn-frame handling, plus the full log.
        let boundaries: Vec<usize> = {
            let recs = Wal::open(&t.log).unwrap().replay().unwrap();
            let mut b = vec![8usize]; // just the magic header (empty log)
            for (lsn, _) in &recs {
                b.push(*lsn as usize);
                b.push(*lsn as usize + 3); // mid-frame torn cut
            }
            b.push(full_log.len());
            b.retain(|&l| l >= 8 && l <= full_log.len());
            b.sort_unstable();
            b.dedup();
            b
        };

        for &cut in &boundaries {
            // Fresh db + truncated log for this trial.
            std::fs::write(&t.db, &initial_db).unwrap();
            std::fs::write(&t.log, &full_log[..cut]).unwrap();

            // Ground truth: replay the truncated log, find committed txns, and
            // apply only their updates to compute the expected page state.
            let visible = Wal::open(&t.log).unwrap().replay().unwrap();
            let winners: std::collections::HashSet<u64> = visible
                .iter()
                .filter_map(|(_, r)| match r {
                    LogRecord::Commit { txn } => Some(*txn),
                    _ => None,
                })
                .collect();
            let mut expected: HashMap<u64, Vec<u8>> = HashMap::new();
            for (_, r) in &visible {
                if let LogRecord::Update {
                    txn,
                    page_id,
                    offset,
                    after,
                    ..
                } = r
                {
                    if winners.contains(txn) {
                        let buf = expected
                            .entry(*page_id)
                            .or_insert_with(|| vec![0u8; PAGE_SIZE]);
                        let o = *offset as usize;
                        buf[o..o + after.len()].copy_from_slice(after);
                    }
                }
            }

            // Recover and compare.
            let mut s = RecoverableStore::open(&t.db, &t.log).unwrap();
            s.recover().unwrap();
            for pid in 1..=N_PAGES {
                let page = s.read_disk_page(pid).unwrap();
                let want = expected
                    .get(&pid)
                    .map(|b| b[PAGE_LSN_BYTES..PAGE_SIZE].to_vec())
                    .unwrap_or_else(|| vec![0u8; PAGE_SIZE - PAGE_LSN_BYTES]);
                assert_eq!(
                    &page.as_slice()[PAGE_LSN_BYTES..PAGE_SIZE],
                    &want[..],
                    "page {pid} mismatch at truncation {cut}"
                );
            }
        }
    }
}
