//! Write-ahead log — the durability substrate for ARIES recovery.
//!
//! ## Framing
//! The log file begins with an 8-byte magic header. Each record is then stored
//! as a frame: `[payload_len: u32][crc32: u32][payload: postcard(LogRecord)]`.
//!
//! ## LSN = offset
//! A record's **LSN is its byte offset in the log file**. This makes "flush up
//! to LSN", random access during undo, and per-record chaining trivial, and lets
//! `prev_lsn` / `undo_next` simply be offsets. LSN `0` is the reserved null
//! sentinel (no real record can start at offset 0 — the magic header lives there).
//!
//! ## Torn tail
//! A crash can leave a half-written final frame. [`Wal::replay`] stops cleanly at
//! the first frame that is short or fails its CRC, treating it as the end of the
//! durable log. This is what makes recovery robust to mid-append crashes.

use crate::disk::{pread_exact, pwrite_all};
use crate::error::{DbError, Result};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::path::Path;

/// A log sequence number — the byte offset of a record in the log file.
pub type Lsn = u64;

/// The null LSN (no record). Real records start after the magic header.
pub const NULL_LSN: Lsn = 0;

const LOG_MAGIC: [u8; 8] = *b"BARRELOG";
/// Offset of the first record (just past the magic header).
const FIRST_LSN: Lsn = LOG_MAGIC.len() as u64;
const FRAME_HEADER_LEN: usize = 8; // u32 len + u32 crc

/// A single write-ahead log record.
///
/// `Update` and `Clr` carry **physiological byte-range** redo/undo information:
/// the page id, an offset within the page, and before/after images of that
/// range. Redo replays `after`; undo replays `before` (recorded in a `Clr`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogRecord {
    /// A transaction has begun.
    Begin { txn: u64 },
    /// A byte-range update to a page.
    Update {
        txn: u64,
        prev_lsn: Lsn,
        page_id: u64,
        offset: u32,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    /// The transaction committed (durability point once this frame is flushed).
    Commit { txn: u64 },
    /// The transaction is being rolled back.
    Abort { txn: u64 },
    /// Compensation log record — the redo-only record written while undoing an
    /// `Update`. `undo_next` points to the next earlier record to undo for this
    /// transaction (or `NULL_LSN` when the transaction is fully undone).
    Clr {
        txn: u64,
        prev_lsn: Lsn,
        undo_next: Lsn,
        page_id: u64,
        offset: u32,
        after: Vec<u8>,
    },
    /// The transaction is fully complete (committed-and-flushed, or fully undone).
    End { txn: u64 },
    /// A fuzzy checkpoint: active transactions (→ last LSN) and the dirty-page
    /// table (page → earliest LSN that dirtied it). Used to bound recovery.
    Checkpoint {
        active: Vec<(u64, Lsn)>,
        dirty: Vec<(u64, Lsn)>,
    },
}

/// The append-only write-ahead log.
pub struct Wal {
    file: File,
    /// Offset at which the next record will be written (== current log length).
    end: Lsn,
}

impl Wal {
    /// Open an existing log or create a new one (writing the magic header).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            pwrite_all(&file, &LOG_MAGIC, 0)?;
            file.sync_all()?;
            Ok(Wal {
                file,
                end: FIRST_LSN,
            })
        } else {
            let mut magic = [0u8; 8];
            pread_exact(&file, &mut magic, 0)?;
            if magic != LOG_MAGIC {
                return Err(DbError::Corruption("bad WAL magic".into()));
            }
            Ok(Wal { file, end: len })
        }
    }

    /// LSN that the next appended record will receive.
    pub fn next_lsn(&self) -> Lsn {
        self.end
    }

    /// Append a record, returning its LSN. Does **not** fsync (call [`Wal::flush`]).
    pub fn append(&mut self, rec: &LogRecord) -> Result<Lsn> {
        let payload = postcard::to_stdvec(rec)
            .map_err(|e| DbError::Corruption(format!("WAL encode: {e}")))?;
        let lsn = self.end;
        let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
        frame.extend_from_slice(&payload);
        pwrite_all(&self.file, &frame, lsn)?;
        self.end += frame.len() as u64;
        Ok(lsn)
    }

    /// Force the log to stable storage. After this returns, every record
    /// appended so far is durable.
    pub fn flush(&mut self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Read the single record stored at `lsn` (used during undo).
    pub fn read_at(&self, lsn: Lsn) -> Result<LogRecord> {
        let mut header = [0u8; FRAME_HEADER_LEN];
        pread_exact(&self.file, &mut header, lsn)?;
        let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let mut payload = vec![0u8; len];
        pread_exact(&self.file, &mut payload, lsn + FRAME_HEADER_LEN as u64)?;
        if crc32fast::hash(&payload) != crc {
            return Err(DbError::Corruption(format!(
                "WAL crc mismatch at lsn {lsn}"
            )));
        }
        postcard::from_bytes(&payload).map_err(|e| DbError::Corruption(format!("WAL decode: {e}")))
    }

    /// Iterate all intact records from the start, in order, as `(lsn, record)`.
    /// Stops at the first torn/corrupt frame (treated as the durable end).
    pub fn replay(&self) -> Result<Vec<(Lsn, LogRecord)>> {
        let file_len = self.file.metadata()?.len();
        let mut out = Vec::new();
        let mut pos = FIRST_LSN;
        while pos + FRAME_HEADER_LEN as u64 <= file_len {
            let mut header = [0u8; FRAME_HEADER_LEN];
            if pread_exact(&self.file, &mut header, pos).is_err() {
                break;
            }
            let len = u32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
            let crc = u32::from_le_bytes(header[4..8].try_into().unwrap());
            let payload_start = pos + FRAME_HEADER_LEN as u64;
            if payload_start + len as u64 > file_len {
                break; // incomplete trailing frame
            }
            let mut payload = vec![0u8; len];
            if pread_exact(&self.file, &mut payload, payload_start).is_err() {
                break;
            }
            if crc32fast::hash(&payload) != crc {
                break; // torn / corrupt frame
            }
            match postcard::from_bytes::<LogRecord>(&payload) {
                Ok(rec) => out.push((pos, rec)),
                Err(_) => break,
            }
            pos = payload_start + len as u64;
        }
        Ok(out)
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
                "barreldb-wal-{}-{}.log",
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

    #[test]
    fn append_then_replay_roundtrip() {
        let tp = TempPath::new();
        let (l0, l1, l2);
        {
            let mut wal = Wal::open(&tp.0).unwrap();
            l0 = wal.append(&LogRecord::Begin { txn: 1 }).unwrap();
            l1 = wal
                .append(&LogRecord::Update {
                    txn: 1,
                    prev_lsn: l0,
                    page_id: 1,
                    offset: 8,
                    before: vec![0, 0],
                    after: vec![9, 9],
                })
                .unwrap();
            l2 = wal.append(&LogRecord::Commit { txn: 1 }).unwrap();
            wal.flush().unwrap();
        }
        let wal = Wal::open(&tp.0).unwrap();
        let recs = wal.replay().unwrap();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].0, l0);
        assert_eq!(recs[1].0, l1);
        assert_eq!(recs[2], (l2, LogRecord::Commit { txn: 1 }));
        // Random access by LSN.
        assert_eq!(wal.read_at(l0).unwrap(), LogRecord::Begin { txn: 1 });
    }

    #[test]
    fn lsns_are_strictly_increasing_offsets() {
        let tp = TempPath::new();
        let mut wal = Wal::open(&tp.0).unwrap();
        let a = wal.append(&LogRecord::Begin { txn: 1 }).unwrap();
        let b = wal.append(&LogRecord::Begin { txn: 2 }).unwrap();
        assert!(b > a && a >= FIRST_LSN);
    }

    #[test]
    fn torn_trailing_frame_is_ignored_on_replay() {
        let tp = TempPath::new();
        let good;
        {
            let mut wal = Wal::open(&tp.0).unwrap();
            good = wal.append(&LogRecord::Begin { txn: 1 }).unwrap();
            wal.append(&LogRecord::Commit { txn: 1 }).unwrap();
            wal.flush().unwrap();
        }
        // Append garbage bytes simulating a half-written frame after a crash.
        {
            use std::io::Write;
            let mut f = OpenOptions::new().append(true).open(&tp.0).unwrap();
            f.write_all(&[0xFF, 0x00, 0x12]).unwrap(); // < frame header, torn
            f.sync_all().unwrap();
        }
        let wal = Wal::open(&tp.0).unwrap();
        let recs = wal.replay().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].0, good);
    }

    #[test]
    fn corrupt_payload_stops_replay() {
        let tp = TempPath::new();
        {
            let mut wal = Wal::open(&tp.0).unwrap();
            wal.append(&LogRecord::Begin { txn: 1 }).unwrap();
            wal.flush().unwrap();
        }
        // Flip a byte in the first record's payload (offset past magic + header).
        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&tp.0)
                .unwrap();
            let target = FIRST_LSN + FRAME_HEADER_LEN as u64;
            f.seek(SeekFrom::Start(target)).unwrap();
            let mut b = [0u8; 1];
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0xFF;
            f.seek(SeekFrom::Start(target)).unwrap();
            f.write_all(&b).unwrap();
            f.sync_all().unwrap();
        }
        let wal = Wal::open(&tp.0).unwrap();
        assert_eq!(wal.replay().unwrap().len(), 0);
    }
}
