//! The disk manager — positioned page I/O against a single database file.
//!
//! Page 0 is the **meta page** (magic, format version, page size, page count).
//! Data pages are 1..page_count. All I/O is page-aligned and positioned (no
//! shared file cursor), so reads can proceed concurrently; the buffer pool
//! serializes access to any individual frame above this layer.

use crate::error::{DbError, Result};
use crate::page::{Page, PageId, PAGE_SIZE};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// File magic identifying a BarrelDB database file.
const MAGIC: [u8; 8] = *b"BARRELDB";
/// On-disk format version. Bump when the file layout changes incompatibly.
const FORMAT_VERSION: u32 = 1;

/// Reads and writes fixed-size [`Page`]s at positioned offsets in a file.
pub struct DiskManager {
    file: File,
    page_count: u64,
}

impl DiskManager {
    /// Open an existing database file, or create and initialize a new one.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        let len = file.metadata()?.len();
        if len == 0 {
            // Brand new file: page_count starts at 1 (the meta page itself).
            let dm = DiskManager {
                file,
                page_count: 1,
            };
            dm.write_meta()?;
            dm.file.set_len(PAGE_SIZE as u64)?;
            dm.file.sync_all()?;
            Ok(dm)
        } else {
            let mut buf = [0u8; PAGE_SIZE];
            pread_exact(&file, &mut buf, 0)?;
            let meta = Meta::from_bytes(&buf)?;
            if meta.page_size != PAGE_SIZE as u32 {
                return Err(DbError::Corruption(format!(
                    "page size mismatch: file has {}, engine uses {}",
                    meta.page_size, PAGE_SIZE
                )));
            }
            if meta.format_version != FORMAT_VERSION {
                return Err(DbError::Corruption(format!(
                    "unsupported format version {}",
                    meta.format_version
                )));
            }
            Ok(DiskManager {
                file,
                page_count: meta.page_count,
            })
        }
    }

    /// Number of pages in the file (including the meta page).
    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    /// Read a page into `page`. Errors if `id` is out of bounds.
    pub fn read_page(&self, id: PageId, page: &mut Page) -> Result<()> {
        self.check_bounds(id)?;
        pread_exact(&self.file, page.as_mut_slice(), id.offset())?;
        Ok(())
    }

    /// Write `page` at `id`. Errors if `id` is out of bounds.
    pub fn write_page(&self, id: PageId, page: &Page) -> Result<()> {
        self.check_bounds(id)?;
        pwrite_all(&self.file, page.as_slice(), id.offset())?;
        Ok(())
    }

    /// Allocate a fresh, zeroed page at the end of the file and return its id.
    /// Persists the updated page count to the meta page.
    pub fn allocate_page(&mut self) -> Result<PageId> {
        let id = PageId(self.page_count);
        let zero = Page::zeroed();
        pwrite_all(&self.file, zero.as_slice(), id.offset())?;
        self.page_count += 1;
        self.write_meta()?;
        Ok(id)
    }

    /// Flush all buffered writes to stable storage.
    pub fn sync(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    fn check_bounds(&self, id: PageId) -> Result<()> {
        if id.0 >= self.page_count {
            Err(DbError::PageOutOfBounds(id.0))
        } else {
            Ok(())
        }
    }

    fn write_meta(&self) -> Result<()> {
        let mut buf = [0u8; PAGE_SIZE];
        Meta {
            format_version: FORMAT_VERSION,
            page_size: PAGE_SIZE as u32,
            page_count: self.page_count,
        }
        .write_into(&mut buf);
        pwrite_all(&self.file, &buf, 0)?;
        Ok(())
    }
}

/// The contents of the meta page (page 0).
struct Meta {
    format_version: u32,
    page_size: u32,
    page_count: u64,
}

impl Meta {
    fn write_into(&self, buf: &mut [u8]) {
        buf[0..8].copy_from_slice(&MAGIC);
        buf[8..12].copy_from_slice(&self.format_version.to_le_bytes());
        buf[12..16].copy_from_slice(&self.page_size.to_le_bytes());
        buf[16..24].copy_from_slice(&self.page_count.to_le_bytes());
    }

    fn from_bytes(buf: &[u8]) -> Result<Self> {
        if buf[..MAGIC.len()] != MAGIC[..] {
            return Err(DbError::Corruption(
                "bad magic — not a BarrelDB file".into(),
            ));
        }
        Ok(Meta {
            format_version: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            page_size: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            page_count: u64::from_le_bytes(buf[16..24].try_into().unwrap()),
        })
    }
}

// --- Positioned I/O shims (cross-platform) ---------------------------------

#[cfg(unix)]
pub(crate) fn pwrite_all(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(unix)]
pub(crate) fn pread_exact(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
pub(crate) fn pwrite_all(file: &File, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        buf = &buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn pread_exact(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        let tmp = buf;
        buf = &mut tmp[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A temp file path that is removed on drop.
    struct TempPath(std::path::PathBuf);

    impl TempPath {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let mut p = std::env::temp_dir();
            p.push(format!(
                "barreldb-test-{}-{}.db",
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

    fn pattern_page(seed: u8) -> Page {
        let mut p = Page::zeroed();
        for (i, b) in p.as_mut_slice().iter_mut().enumerate() {
            *b = seed.wrapping_add(i as u8);
        }
        p
    }

    #[test]
    fn new_db_has_only_meta_page() {
        let tp = TempPath::new();
        let dm = DiskManager::open(&tp.0).unwrap();
        assert_eq!(dm.page_count(), 1);
    }

    #[test]
    fn allocate_write_read_roundtrip() {
        let tp = TempPath::new();
        let mut dm = DiskManager::open(&tp.0).unwrap();

        let id = dm.allocate_page().unwrap();
        assert_eq!(id, PageId(1));
        assert_eq!(dm.page_count(), 2);

        let w = pattern_page(7);
        dm.write_page(id, &w).unwrap();

        let mut r = Page::zeroed();
        dm.read_page(id, &mut r).unwrap();
        assert_eq!(w.as_slice(), r.as_slice());
    }

    #[test]
    fn data_and_page_count_persist_across_reopen() {
        let tp = TempPath::new();
        let id;
        {
            let mut dm = DiskManager::open(&tp.0).unwrap();
            id = dm.allocate_page().unwrap();
            dm.write_page(id, &pattern_page(42)).unwrap();
            dm.sync().unwrap();
        }
        let dm = DiskManager::open(&tp.0).unwrap();
        assert_eq!(dm.page_count(), 2);
        let mut r = Page::zeroed();
        dm.read_page(id, &mut r).unwrap();
        assert_eq!(r.as_slice(), pattern_page(42).as_slice());
    }

    #[test]
    fn reject_reopen_of_non_barreldb_file() {
        let tp = TempPath::new();
        std::fs::write(&tp.0, vec![0xAB; PAGE_SIZE]).unwrap();
        assert!(matches!(
            DiskManager::open(&tp.0),
            Err(DbError::Corruption(_))
        ));
    }

    #[test]
    fn read_out_of_bounds_errors() {
        let tp = TempPath::new();
        let dm = DiskManager::open(&tp.0).unwrap();
        let mut r = Page::zeroed();
        assert!(matches!(
            dm.read_page(PageId(5), &mut r),
            Err(DbError::PageOutOfBounds(5))
        ));
    }
}
