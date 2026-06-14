//! A B+tree access method — an ordered, durable map from `i64` keys to `u64`
//! values, used by the engine for secondary indexes.
//!
//! Like the heap, every node mutation is routed through
//! [`RecoverableStore::update`], so the tree is WAL-logged and crash-recoverable.
//! Keys are **unique** (a duplicate insert returns [`DbError::DuplicateKey`]),
//! which is what a unique index needs; the engine packs a record location into
//! the `u64` value.
//!
//! The **root keeps a stable page id**: when the root overflows, its contents are
//! copied to a fresh child and the root page is reinitialized as the new internal
//! node. Callers (the catalog) can therefore remember a tree by its root page id.
//!
//! ## Node layout (within a page's data region, after the 8-byte page-LSN)
//! ```text
//! [type:u8][count:u16][hdr8:u64][ entries... ]
//! leaf:     hdr8 = next-leaf pointer;  entries = keys[count] then values[count]
//! internal: hdr8 = child[0];           entries = keys[count] then child[1..=count]
//! ```

use crate::error::{DbError, Result};
use crate::page::{Page, PAGE_SIZE};
use crate::recovery::RecoverableStore;

/// Max keys per node before a split. Bounded so the serialized node always fits
/// the page data region (`11 + count*16` bytes, vs. `PAGE_SIZE - 8`).
const MAX_KEYS: usize = 500;

const DATA: usize = 8; // node data begins after the page-LSN header
const H_TYPE: usize = 0;
const H_COUNT: usize = 1;
const H_HDR8: usize = 3;
const ENTRIES: usize = 11;

enum Node {
    Leaf {
        keys: Vec<i64>,
        vals: Vec<u64>,
        next: u64,
    },
    Internal {
        keys: Vec<i64>,
        children: Vec<u64>, // len == keys.len() + 1
    },
}

fn read_i64(d: &[u8], at: usize) -> i64 {
    i64::from_le_bytes(d[at..at + 8].try_into().unwrap())
}
fn read_u64(d: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(d[at..at + 8].try_into().unwrap())
}

fn read_node(page: &Page) -> Node {
    let d = &page.as_slice()[DATA..];
    let count = u16::from_le_bytes(d[H_COUNT..H_COUNT + 2].try_into().unwrap()) as usize;
    let hdr8 = read_u64(d, H_HDR8);
    if d[H_TYPE] == 0 {
        let kbase = ENTRIES;
        let vbase = ENTRIES + count * 8;
        let keys = (0..count).map(|i| read_i64(d, kbase + i * 8)).collect();
        let vals = (0..count).map(|i| read_u64(d, vbase + i * 8)).collect();
        Node::Leaf {
            keys,
            vals,
            next: hdr8,
        }
    } else {
        let kbase = ENTRIES;
        let cbase = ENTRIES + count * 8;
        let keys: Vec<i64> = (0..count).map(|i| read_i64(d, kbase + i * 8)).collect();
        let mut children = Vec::with_capacity(count + 1);
        children.push(hdr8);
        for i in 0..count {
            children.push(read_u64(d, cbase + i * 8));
        }
        Node::Internal { keys, children }
    }
}

fn write_node(store: &mut RecoverableStore, txn: u64, page: u64, node: &Node) -> Result<()> {
    let mut buf = Vec::with_capacity(ENTRIES + MAX_KEYS * 16);
    match node {
        Node::Leaf { keys, vals, next } => {
            debug_assert_eq!(keys.len(), vals.len());
            buf.push(0);
            buf.extend_from_slice(&(keys.len() as u16).to_le_bytes());
            buf.extend_from_slice(&next.to_le_bytes());
            for k in keys {
                buf.extend_from_slice(&k.to_le_bytes());
            }
            for v in vals {
                buf.extend_from_slice(&v.to_le_bytes());
            }
        }
        Node::Internal { keys, children } => {
            debug_assert_eq!(children.len(), keys.len() + 1);
            buf.push(1);
            buf.extend_from_slice(&(keys.len() as u16).to_le_bytes());
            buf.extend_from_slice(&children[0].to_le_bytes());
            for k in keys {
                buf.extend_from_slice(&k.to_le_bytes());
            }
            for c in &children[1..] {
                buf.extend_from_slice(&c.to_le_bytes());
            }
        }
    }
    debug_assert!(buf.len() <= PAGE_SIZE - DATA);
    store.update(txn, page, DATA as u32, &buf)
}

/// Create an empty tree (a single empty leaf) and return its root page id.
pub fn create(store: &mut RecoverableStore, txn: u64) -> Result<u64> {
    let root = store.allocate()?;
    write_node(
        store,
        txn,
        root,
        &Node::Leaf {
            keys: Vec::new(),
            vals: Vec::new(),
            next: 0,
        },
    )?;
    Ok(root)
}

/// Insert a unique `key → value`. Returns [`DbError::DuplicateKey`] if present.
pub fn insert(
    store: &mut RecoverableStore,
    txn: u64,
    root: u64,
    key: i64,
    value: u64,
) -> Result<()> {
    if let Some((sep, right)) = insert_rec(store, txn, root, key, value)? {
        // Root overflowed: copy its contents to a new left child, then turn the
        // (stable) root page into an internal node over [left, right].
        let left = store.allocate()?;
        let root_node = read_node(&store.get_page(root)?);
        write_node(store, txn, left, &root_node)?;
        write_node(
            store,
            txn,
            root,
            &Node::Internal {
                keys: vec![sep],
                children: vec![left, right],
            },
        )?;
    }
    Ok(())
}

/// Recursive insert. Returns `Some((separator, new_right_page))` if `page` split.
fn insert_rec(
    store: &mut RecoverableStore,
    txn: u64,
    page: u64,
    key: i64,
    value: u64,
) -> Result<Option<(i64, u64)>> {
    match read_node(&store.get_page(page)?) {
        Node::Leaf {
            mut keys,
            mut vals,
            next,
        } => {
            match keys.binary_search(&key) {
                Ok(_) => return Err(DbError::DuplicateKey),
                Err(pos) => {
                    keys.insert(pos, key);
                    vals.insert(pos, value);
                }
            }
            if keys.len() <= MAX_KEYS {
                write_node(store, txn, page, &Node::Leaf { keys, vals, next })?;
                Ok(None)
            } else {
                let mid = keys.len() / 2;
                let right_keys = keys.split_off(mid);
                let right_vals = vals.split_off(mid);
                let sep = right_keys[0];
                let new_page = store.allocate()?;
                write_node(
                    store,
                    txn,
                    new_page,
                    &Node::Leaf {
                        keys: right_keys,
                        vals: right_vals,
                        next,
                    },
                )?;
                write_node(
                    store,
                    txn,
                    page,
                    &Node::Leaf {
                        keys,
                        vals,
                        next: new_page,
                    },
                )?;
                Ok(Some((sep, new_page)))
            }
        }
        Node::Internal {
            mut keys,
            mut children,
        } => {
            let idx = keys.partition_point(|&k| k <= key);
            let child = children[idx];
            match insert_rec(store, txn, child, key, value)? {
                None => Ok(None),
                Some((sep, right_page)) => {
                    keys.insert(idx, sep);
                    children.insert(idx + 1, right_page);
                    if keys.len() <= MAX_KEYS {
                        write_node(store, txn, page, &Node::Internal { keys, children })?;
                        Ok(None)
                    } else {
                        let mid = keys.len() / 2;
                        let up_key = keys[mid];
                        let right_keys = keys.split_off(mid + 1);
                        keys.truncate(mid); // drop the median (moves up)
                        let right_children = children.split_off(mid + 1);
                        let new_page = store.allocate()?;
                        write_node(
                            store,
                            txn,
                            new_page,
                            &Node::Internal {
                                keys: right_keys,
                                children: right_children,
                            },
                        )?;
                        write_node(store, txn, page, &Node::Internal { keys, children })?;
                        Ok(Some((up_key, new_page)))
                    }
                }
            }
        }
    }
}

/// Remove `key` from the tree, returning whether it was present. Leaves are not
/// rebalanced (they may underflow), which keeps deletes cheap and searches
/// correct; re-inserting a previously deleted key works normally.
pub fn delete(store: &mut RecoverableStore, txn: u64, root: u64, key: i64) -> Result<bool> {
    let leaf = find_leaf(store, root, key)?;
    match read_node(&store.get_page(leaf)?) {
        Node::Leaf {
            mut keys,
            mut vals,
            next,
        } => match keys.binary_search(&key) {
            Ok(pos) => {
                keys.remove(pos);
                vals.remove(pos);
                write_node(store, txn, leaf, &Node::Leaf { keys, vals, next })?;
                Ok(true)
            }
            Err(_) => Ok(false),
        },
        Node::Internal { .. } => unreachable!("find_leaf returned an internal node"),
    }
}

fn find_leaf(store: &mut RecoverableStore, root: u64, key: i64) -> Result<u64> {
    let mut page = root;
    loop {
        match read_node(&store.get_page(page)?) {
            Node::Leaf { .. } => return Ok(page),
            Node::Internal { keys, children } => {
                page = children[keys.partition_point(|&k| k <= key)];
            }
        }
    }
}

/// Look up the value for `key`, if present.
pub fn get(store: &mut RecoverableStore, root: u64, key: i64) -> Result<Option<u64>> {
    let leaf = find_leaf(store, root, key)?;
    match read_node(&store.get_page(leaf)?) {
        Node::Leaf { keys, vals, .. } => Ok(keys.binary_search(&key).ok().map(|i| vals[i])),
        Node::Internal { .. } => unreachable!("find_leaf returned an internal node"),
    }
}

/// Collect all `(key, value)` pairs with `lo <= key <= hi`, in ascending order,
/// by walking leaves via their sibling pointers.
pub fn range(store: &mut RecoverableStore, root: u64, lo: i64, hi: i64) -> Result<Vec<(i64, u64)>> {
    let mut out = Vec::new();
    let mut page = find_leaf(store, root, lo)?;
    loop {
        let node = read_node(&store.get_page(page)?);
        let Node::Leaf { keys, vals, next } = node else {
            break; // sibling pointers only ever reference leaves
        };
        for i in 0..keys.len() {
            if keys[i] >= lo && keys[i] <= hi {
                out.push((keys[i], vals[i]));
            }
        }
        let past_hi = keys.last().is_none_or(|&k| k > hi);
        if next == 0 || past_hi {
            break;
        }
        page = next;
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
            db.push(format!("barreldb-bt-{}-{}.db", std::process::id(), id));
            let mut log = std::env::temp_dir();
            log.push(format!("barreldb-bt-{}-{}.log", std::process::id(), id));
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
    fn insert_get_and_duplicate() {
        let t = TempDb::new();
        let mut s = t.open();
        let tx = s.begin().unwrap();
        let root = create(&mut s, tx).unwrap();
        for (k, v) in [(5, 50), (1, 10), (3, 30)] {
            insert(&mut s, tx, root, k, v).unwrap();
        }
        s.commit(tx).unwrap();

        assert_eq!(get(&mut s, root, 3).unwrap(), Some(30));
        assert_eq!(get(&mut s, root, 1).unwrap(), Some(10));
        assert_eq!(get(&mut s, root, 9).unwrap(), None);

        let tx = s.begin().unwrap();
        assert!(matches!(
            insert(&mut s, tx, root, 3, 99),
            Err(DbError::DuplicateKey)
        ));
    }

    #[test]
    fn many_keys_force_splits_and_stay_sorted() {
        let t = TempDb::new();
        let mut s = t.open();
        let tx = s.begin().unwrap();
        let root = create(&mut s, tx).unwrap();
        // Insert distinct keys in a scrambled order; far exceeds MAX_KEYS so the
        // tree becomes multi-level with internal splits.
        let n: i64 = 3000;
        let mut order: Vec<i64> = (0..n).collect();
        order.sort_by_key(|&x| (x * 7 + 13) % n); // deterministic shuffle
        for &k in &order {
            insert(&mut s, tx, root, k, (k as u64) * 100).unwrap();
        }
        s.commit(tx).unwrap();

        for k in 0..n {
            assert_eq!(get(&mut s, root, k).unwrap(), Some((k as u64) * 100));
        }
        let r = range(&mut s, root, 10, 20).unwrap();
        let keys: Vec<i64> = r.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, (10..=20).collect::<Vec<_>>());
    }

    #[test]
    fn survives_crash_recovery() {
        let t = TempDb::new();
        let root;
        {
            let mut s = t.open();
            let tx = s.begin().unwrap();
            root = create(&mut s, tx).unwrap();
            for k in 0..1000 {
                insert(&mut s, tx, root, k, k as u64).unwrap();
            }
            s.commit(tx).unwrap();
            // crash without checkpoint
        }
        let mut s = t.open();
        s.recover().unwrap();
        assert_eq!(get(&mut s, root, 0).unwrap(), Some(0));
        assert_eq!(get(&mut s, root, 999).unwrap(), Some(999));
        assert_eq!(range(&mut s, root, 0, 999).unwrap().len(), 1000);
    }
}
