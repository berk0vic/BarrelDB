//! Persistence of the [`Catalog`] to a reserved page.
//!
//! The catalog lives on a fixed page (`CATALOG_PAGE`), stored as
//! `[len: u32][postcard(Catalog)]` in the page's data region. It is rewritten
//! (transactionally, via the WAL) on every DDL change and reloaded on open.
//!
//! Phase-1a limitation: the catalog must fit in a single page. Spanning it
//! across a page chain is a straightforward follow-up.

use crate::EngineError;
use db_core::recovery::RecoverableStore;
use db_core::PAGE_SIZE;
use db_sql::Catalog;

/// The page that holds the catalog (allocated right after the meta page).
pub const CATALOG_PAGE: u64 = 1;

/// Start of the catalog blob within the page (after the 8-byte page-LSN header).
const BLOB_OFFSET: usize = 8;
const LEN_BYTES: usize = 4;
const MAX_BLOB: usize = PAGE_SIZE - BLOB_OFFSET - LEN_BYTES;

/// Serialize and write the catalog to its page within transaction `txn`.
pub fn save(store: &mut RecoverableStore, txn: u64, catalog: &Catalog) -> Result<(), EngineError> {
    let bytes = postcard::to_stdvec(catalog)
        .map_err(|e| EngineError::CatalogCorrupt(format!("encode: {e}")))?;
    if bytes.len() > MAX_BLOB {
        return Err(EngineError::CatalogTooLarge);
    }
    let mut buf = Vec::with_capacity(LEN_BYTES + bytes.len());
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(&bytes);
    store.update(txn, CATALOG_PAGE, BLOB_OFFSET as u32, &buf)?;
    Ok(())
}

/// Read and deserialize the catalog from its page. A zero-length blob (fresh
/// database) yields an empty catalog.
pub fn load(store: &mut RecoverableStore) -> Result<Catalog, EngineError> {
    let page = store.get_page(CATALOG_PAGE)?;
    let bytes = page.as_slice();
    let len = u32::from_le_bytes(
        bytes[BLOB_OFFSET..BLOB_OFFSET + LEN_BYTES]
            .try_into()
            .unwrap(),
    ) as usize;
    if len == 0 {
        return Ok(Catalog::new());
    }
    let start = BLOB_OFFSET + LEN_BYTES;
    let blob = bytes
        .get(start..start + len)
        .ok_or_else(|| EngineError::CatalogCorrupt("blob length out of bounds".into()))?;
    postcard::from_bytes(blob).map_err(|e| EngineError::CatalogCorrupt(format!("decode: {e}")))
}
