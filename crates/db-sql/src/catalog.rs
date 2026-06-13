//! The catalog — schema metadata for tables.
//!
//! The catalog is a plain serializable value; `db-engine` persists it to a
//! reserved page and reloads it on open.

use crate::value::DataType;
use serde::{Deserialize, Serialize};

/// A column definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
}

/// A unique secondary index over one (INT) column, backed by a B+tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSchema {
    pub name: String,
    /// Index of the indexed column within the table's `columns`.
    pub column: usize,
    /// Root page of the index's B+tree.
    pub root_page: u64,
}

/// A table's schema plus the heap pages and indexes backing it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    pub name: String,
    pub columns: Vec<Column>,
    /// First page of the table's heap (head of the page chain).
    pub first_page: u64,
    /// Current tail page of the heap (where inserts are attempted first).
    pub last_page: u64,
    /// Secondary indexes on this table.
    #[serde(default)]
    pub indexes: Vec<IndexSchema>,
}

impl TableSchema {
    /// The ordered column types, as needed by the tuple codec.
    pub fn column_types(&self) -> Vec<DataType> {
        self.columns.iter().map(|c| c.ty).collect()
    }

    /// Resolve a column name to its index (case-insensitive).
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// The index on `column`, if any.
    pub fn index_on(&self, column: usize) -> Option<&IndexSchema> {
        self.indexes.iter().find(|ix| ix.column == column)
    }
}

/// The set of all tables.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Catalog {
    pub tables: Vec<TableSchema>,
}

impl Catalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a table by name (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&TableSchema> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// Mutable lookup of a table by name (case-insensitive).
    pub fn get_mut(&mut self, name: &str) -> Option<&mut TableSchema> {
        self.tables
            .iter_mut()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// Add a new table. Returns `false` if a table of that name already exists.
    pub fn add(&mut self, table: TableSchema) -> bool {
        if self.get(&table.name).is_some() {
            return false;
        }
        self.tables.push(table);
        true
    }
}
