//! Fixed-size page primitives — the unit of disk I/O and buffering.
//!
//! Higher layers (buffer pool, B+tree, WAL) operate in terms of [`PageId`] and
//! [`Page`]. The slotted-page tuple layout is added in Phase 1a on top of these.

/// Size of a single page in bytes. 8 KiB, matching common relational engines
/// (Postgres uses 8 KiB; SQLite defaults to 4 KiB). Chosen for a balance of I/O
/// amortization and buffer-pool granularity.
pub const PAGE_SIZE: usize = 8 * 1024;

/// Logical identifier of a page within a database file.
///
/// Page 0 is reserved for the file header/meta page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageId(pub u64);

impl PageId {
    /// Byte offset of this page within the database file.
    pub fn offset(self) -> u64 {
        self.0 * PAGE_SIZE as u64
    }
}

/// A raw, fixed-size, heap-allocated page buffer.
///
/// This is deliberately just bytes; the slotted-page header and tuple directory
/// are layered on by the heap access method.
#[derive(Clone)]
pub struct Page {
    data: Box<[u8; PAGE_SIZE]>,
}

impl Page {
    /// Allocate a new zeroed page.
    pub fn zeroed() -> Self {
        Page {
            data: Box::new([0u8; PAGE_SIZE]),
        }
    }

    /// Read-only view of the page bytes.
    pub fn as_slice(&self) -> &[u8] {
        self.data.as_slice()
    }

    /// Mutable view of the page bytes.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.data.as_mut_slice()
    }
}

impl Default for Page {
    fn default() -> Self {
        Self::zeroed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_offsets_are_page_aligned() {
        assert_eq!(PageId(0).offset(), 0);
        assert_eq!(PageId(1).offset(), PAGE_SIZE as u64);
        assert_eq!(PageId(10).offset(), 10 * PAGE_SIZE as u64);
    }

    #[test]
    fn zeroed_page_is_all_zero() {
        let p = Page::zeroed();
        assert_eq!(p.as_slice().len(), PAGE_SIZE);
        assert!(p.as_slice().iter().all(|&b| b == 0));
    }
}
