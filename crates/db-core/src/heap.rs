//! Heap files — unordered collections of variable-length records, the storage
//! for tables.
//!
//! A heap is a singly-linked chain of **slotted pages**. Every mutation is
//! routed through [`RecoverableStore::update`], so heap contents are
//! WAL-logged and crash-recoverable for free.
//!
//! ## Slotted page layout (within a page's data region)
//! ```text
//! byte 0           8        16          18        20
//! +----------------+--------+-----------+---------+----------------------------+
//! | page-LSN (u64) | next   | slot_cnt  | free_end| slot dir →   ← record data |
//! |  (store-owned) | (u64)  |  (u16)    |  (u16)  | [off:u16,len:u16] ...       |
//! +----------------+--------+-----------+---------+----------------------------+
//! ```
//! The slot directory grows upward from offset 20; record data grows downward
//! from `free_end` (initially `PAGE_SIZE`). A slot with `len == 0` is a tombstone.

use crate::error::{DbError, Result};
use crate::page::{Page, PAGE_SIZE};
use crate::recovery::RecoverableStore;

const H_NEXT: usize = 8; // u64 next-page pointer (0 = end of chain)
const H_SLOT_COUNT: usize = 16; // u16
const H_FREE_END: usize = 18; // u16
const SLOT_DIR_START: usize = 20;
const SLOT_SIZE: usize = 4; // u16 offset + u16 length

/// Identifies one record by its page and slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordId {
    pub page: u64,
    pub slot: u16,
}

fn rd_u16(p: &Page, at: usize) -> usize {
    u16::from_le_bytes(p.as_slice()[at..at + 2].try_into().unwrap()) as usize
}

fn rd_u64(p: &Page, at: usize) -> u64 {
    u64::from_le_bytes(p.as_slice()[at..at + 8].try_into().unwrap())
}

/// The next page in the chain, or 0 if this is the tail.
pub fn next_page(p: &Page) -> u64 {
    rd_u64(p, H_NEXT)
}

/// Number of slots (live or tombstoned) in the slot directory.
pub fn slot_count(p: &Page) -> usize {
    rd_u16(p, H_SLOT_COUNT)
}

fn free_end(p: &Page) -> usize {
    rd_u16(p, H_FREE_END)
}

fn slot(p: &Page, i: usize) -> (usize, usize) {
    let base = SLOT_DIR_START + i * SLOT_SIZE;
    (rd_u16(p, base), rd_u16(p, base + 2))
}

/// Initialize an freshly allocated page as an empty heap page.
pub fn format_page(store: &mut RecoverableStore, txn: u64, page_id: u64) -> Result<()> {
    // Write next(8) + slot_count(2) + free_end(2) = 12 bytes starting at H_NEXT.
    let mut hdr = [0u8; 12];
    hdr[0..8].copy_from_slice(&0u64.to_le_bytes()); // next = 0
    hdr[8..10].copy_from_slice(&0u16.to_le_bytes()); // slot_count = 0
    hdr[10..12].copy_from_slice(&(PAGE_SIZE as u16).to_le_bytes()); // free_end = PAGE_SIZE
    store.update(txn, page_id, H_NEXT as u32, &hdr)
}

fn set_next(store: &mut RecoverableStore, txn: u64, page_id: u64, next: u64) -> Result<()> {
    store.update(txn, page_id, H_NEXT as u32, &next.to_le_bytes())
}

/// Try to insert `rec` into `page_id`. Returns the slot index, or `None` if the
/// page lacks room.
fn insert_into_page(
    store: &mut RecoverableStore,
    txn: u64,
    page_id: u64,
    rec: &[u8],
) -> Result<Option<u16>> {
    let page = store.get_page(page_id)?;
    let sc = slot_count(&page);
    let fe = free_end(&page);
    let slot_dir_end = SLOT_DIR_START + sc * SLOT_SIZE;
    let need = rec.len() + SLOT_SIZE;
    if fe < slot_dir_end || fe - slot_dir_end < need {
        return Ok(None);
    }

    let data_off = fe - rec.len();
    // 1. record bytes
    store.update(txn, page_id, data_off as u32, rec)?;
    // 2. slot directory entry [off:u16][len:u16]
    let mut slot_bytes = [0u8; SLOT_SIZE];
    slot_bytes[0..2].copy_from_slice(&(data_off as u16).to_le_bytes());
    slot_bytes[2..4].copy_from_slice(&(rec.len() as u16).to_le_bytes());
    store.update(txn, page_id, slot_dir_end as u32, &slot_bytes)?;
    // 3. header slot_count + free_end (contiguous at H_SLOT_COUNT..H_SLOT_COUNT+4)
    let mut hdr = [0u8; 4];
    hdr[0..2].copy_from_slice(&((sc + 1) as u16).to_le_bytes());
    hdr[2..4].copy_from_slice(&(data_off as u16).to_le_bytes());
    store.update(txn, page_id, H_SLOT_COUNT as u32, &hdr)?;

    Ok(Some(sc as u16))
}

/// Insert a record into the heap whose tail page is `last_page`.
///
/// Returns the new [`RecordId`] and, when a new tail page had to be allocated,
/// its id — the caller persists that as the table's new `last_page`.
pub fn insert(
    store: &mut RecoverableStore,
    txn: u64,
    last_page: u64,
    rec: &[u8],
) -> Result<(RecordId, Option<u64>)> {
    if let Some(slot) = insert_into_page(store, txn, last_page, rec)? {
        return Ok((
            RecordId {
                page: last_page,
                slot,
            },
            None,
        ));
    }
    // Tail page is full: allocate, format, link, and insert there.
    let np = store.allocate()?;
    format_page(store, txn, np)?;
    set_next(store, txn, last_page, np)?;
    match insert_into_page(store, txn, np, rec)? {
        Some(slot) => Ok((RecordId { page: np, slot }, Some(np))),
        None => Err(DbError::Corruption(format!(
            "record of {} bytes is too large for an empty page",
            rec.len()
        ))),
    }
}

/// Delete a record by [`RecordId`], tombstoning its slot (setting `len = 0`).
/// The slot directory keeps its place; scans and [`get`] skip tombstones.
pub fn delete(store: &mut RecoverableStore, txn: u64, rid: RecordId) -> Result<()> {
    let len_off = SLOT_DIR_START + rid.slot as usize * SLOT_SIZE + 2;
    store.update(txn, rid.page, len_off as u32, &0u16.to_le_bytes())
}

/// Read a single record by its [`RecordId`], or `None` if the slot is empty
/// (tombstoned) or out of range. Used for index lookups that resolve a key to a
/// record location.
pub fn get(store: &mut RecoverableStore, rid: RecordId) -> Result<Option<Vec<u8>>> {
    let page = store.get_page(rid.page)?;
    let i = rid.slot as usize;
    if i >= slot_count(&page) {
        return Ok(None);
    }
    let (off, len) = slot(&page, i);
    if len == 0 {
        return Ok(None);
    }
    Ok(Some(page.as_slice()[off..off + len].to_vec()))
}

/// Scan every live record in the heap starting at `first_page`, in chain/slot
/// order, returning `(RecordId, bytes)` pairs.
pub fn scan(store: &mut RecoverableStore, first_page: u64) -> Result<Vec<(RecordId, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pid = first_page;
    while pid != 0 {
        let page = store.get_page(pid)?;
        let sc = slot_count(&page);
        for i in 0..sc {
            let (off, len) = slot(&page, i);
            if len > 0 {
                out.push((
                    RecordId {
                        page: pid,
                        slot: i as u16,
                    },
                    page.as_slice()[off..off + len].to_vec(),
                ));
            }
        }
        pid = next_page(&page);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempDb {
        db: std::path::PathBuf,
        log: std::path::PathBuf,
    }
    impl TempDb {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let id = N.fetch_add(1, Ordering::Relaxed);
            let mut db = std::env::temp_dir();
            db.push(format!("barreldb-heap-{}-{}.db", std::process::id(), id));
            let mut log = std::env::temp_dir();
            log.push(format!("barreldb-heap-{}-{}.log", std::process::id(), id));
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

    #[test]
    fn insert_and_scan_in_order() {
        let t = TempDb::new();
        let mut s = t.open();
        let first = s.allocate().unwrap();
        let tx = s.begin().unwrap();
        format_page(&mut s, tx, first).unwrap();
        for r in [&b"alpha"[..], b"beta", b"gamma"] {
            insert(&mut s, tx, first, r).unwrap();
        }
        s.commit(tx).unwrap();

        let recs = scan(&mut s, first).unwrap();
        let bodies: Vec<_> = recs.iter().map(|(_, b)| b.clone()).collect();
        assert_eq!(
            bodies,
            vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]
        );
    }

    #[test]
    fn spills_to_new_page_and_scans_whole_chain() {
        let t = TempDb::new();
        let mut s = t.open();
        let first = s.allocate().unwrap();
        let tx = s.begin().unwrap();
        format_page(&mut s, tx, first).unwrap();

        let rec = vec![0xABu8; 200];
        let mut last = first;
        let mut spilled = false;
        let count = 100; // 100 * (200+4) ≈ 20KB > one 8KB page
        for _ in 0..count {
            let (_rid, new_last) = insert(&mut s, tx, last, &rec).unwrap();
            if let Some(np) = new_last {
                last = np;
                spilled = true;
            }
        }
        s.commit(tx).unwrap();

        assert!(spilled, "should have allocated additional pages");
        assert_ne!(first, last);
        assert_eq!(scan(&mut s, first).unwrap().len(), count);
    }

    #[test]
    fn committed_inserts_survive_crash_recovery() {
        let t = TempDb::new();
        let first;
        {
            let mut s = t.open();
            first = s.allocate().unwrap();
            let tx = s.begin().unwrap();
            format_page(&mut s, tx, first).unwrap();
            insert(&mut s, tx, first, b"durable").unwrap();
            s.commit(tx).unwrap();
            // crash: drop without flushing data pages
        }
        let mut s = t.open();
        s.recover().unwrap();
        let recs = scan(&mut s, first).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].1, b"durable".to_vec());
    }

    #[test]
    fn uncommitted_inserts_are_rolled_back() {
        let t = TempDb::new();
        let first;
        {
            let mut s = t.open();
            first = s.allocate().unwrap();
            let setup = s.begin().unwrap();
            format_page(&mut s, setup, first).unwrap();
            s.commit(setup).unwrap();

            let tx = s.begin().unwrap();
            insert(&mut s, tx, first, b"ghost").unwrap();
            s.force_page_to_disk_for_test(first).unwrap(); // steal
                                                           // crash without commit
        }
        let mut s = t.open();
        s.recover().unwrap();
        assert_eq!(scan(&mut s, first).unwrap().len(), 0);
    }
}
