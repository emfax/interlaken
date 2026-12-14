//! Table, column and index definitions, and the specifications DDL takes.

use crate::encoding::{ColumnType, SortOrder};

/// Identifies a table. User tables start at [`TableId::FIRST_USER`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TableId(pub(crate) i32);

impl TableId {
    /// The first ID handed to user objects; 1–99 are reserved for system tables.
    pub const FIRST_USER: i32 = 100;

    /// Return the raw ID, as stored in keys.
    #[must_use]
    pub const fn get(self) -> i32 {
        self.0
    }

    /// Return how the table with this ID is backed up: separate tables
    /// have IDs at or above 2^30, so every key says which it is (ADR-0045).
    #[must_use]
    pub const fn backup(self) -> TableBackup {
        if self.0 >= crate::engine::spaces::SEPARATE_TABLE_BASE { TableBackup::Separate } else { TableBackup::Main }
    }
}

/// Identifies an index. Index 0 of every table is its primary row storage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IndexId(pub(crate) i32);

impl IndexId {
    /// The pseudo-index holding a table's rows, keyed by primary key.
    pub const PRIMARY: Self = Self(0);

    /// Return the raw ID, as stored in keys.
    #[must_use]
    pub const fn get(self) -> i32 {
        self.0
    }
}

/// A column: name, type and nullability.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    /// Column name, unique within its table.
    pub name: String,
    /// Column type.
    pub ty: ColumnType,
    /// Whether the column accepts NULL.
    pub nullable: bool,
}

impl ColumnDef {
    /// Construct a nullable column.
    #[must_use]
    pub fn new(name: impl Into<String>, ty: ColumnType) -> Self {
        Self {
            name: name.into(),
            ty,
            nullable: true,
        }
    }

    /// Return the column marked NOT NULL.
    #[must_use]
    pub fn not_null(mut self) -> Self {
        self.nullable = false;
        self
    }
}

/// One column of an index key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndexColumn {
    /// Position of the column in its table.
    pub column: usize,
    /// Direction and NULL placement in the index.
    pub order: SortOrder,
}

/// A secondary index, as stored in the catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexDef {
    pub(crate) id: IndexId,
    pub(crate) name: String,
    pub(crate) columns: Vec<IndexColumn>,
    pub(crate) unique: bool,
    pub(crate) nulls_distinct: bool,
}

impl IndexDef {
    /// Return the index ID.
    #[must_use]
    pub fn id(&self) -> IndexId {
        self.id
    }

    /// Return the index name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return the indexed columns in key order.
    #[must_use]
    pub fn columns(&self) -> &[IndexColumn] {
        &self.columns
    }

    /// Return `true` for a unique index.
    #[must_use]
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    /// Return `false` if a unique index treats NULLs as equal to each
    /// other, as Postgres's `NULLS NOT DISTINCT`, so two keys that differ
    /// only in being NULL conflict; `true` (the default) if keys with a
    /// NULL never conflict.
    #[must_use]
    pub fn nulls_distinct(&self) -> bool {
        self.nulls_distinct
    }
}

/// A table definition, read from the catalog at a transaction's snapshot.
///
/// Only the catalog constructs these. Use a definition only in the
/// transaction that read it: the row layer registers a dependency on the
/// definition, so a concurrent DDL change aborts the transaction instead of
/// leaving rows and indexes out of step (ADR-0007).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableDef {
    pub(crate) id: TableId,
    pub(crate) name: String,
    pub(crate) schema_version: u32,
    pub(crate) columns: Vec<ColumnDef>,
    pub(crate) primary_key: Vec<usize>,
    pub(crate) indexes: Vec<IndexDef>,
}

impl TableDef {
    /// Return the table ID.
    #[must_use]
    pub fn id(&self) -> TableId {
        self.id
    }

    /// Return the table name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return how the table is backed up (ADR-0045).
    #[must_use]
    pub fn backup(&self) -> TableBackup {
        self.id.backup()
    }

    /// Return the schema version, incremented by every DDL change to the table.
    #[must_use]
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    /// Return the columns in order.
    #[must_use]
    pub fn columns(&self) -> &[ColumnDef] {
        &self.columns
    }

    /// Return the positions of the primary key columns, in key order.
    #[must_use]
    pub fn primary_key(&self) -> &[usize] {
        &self.primary_key
    }

    /// Return the secondary indexes.
    #[must_use]
    pub fn indexes(&self) -> &[IndexDef] {
        &self.indexes
    }

    /// Return the position of the column called `name`.
    #[must_use]
    pub fn column_position(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Return the index called `name`.
    #[must_use]
    pub fn index(&self, name: &str) -> Option<&IndexDef> {
        self.indexes.iter().find(|i| i.name == name)
    }

    /// Return the column types in order.
    #[must_use]
    pub fn types(&self) -> Vec<ColumnType> {
        self.columns.iter().map(|c| c.ty).collect()
    }
}

/// What [`create_table`](crate::catalog::create_table) creates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSpec {
    /// Table name. Names starting with `sys_` are reserved.
    pub name: String,
    /// Columns in order. Primary key columns are made NOT NULL.
    pub columns: Vec<ColumnDef>,
    /// Names of the primary key columns, in key order.
    pub primary_key: Vec<String>,
    /// How the table is backed up, fixed when it's created (ADR-0045).
    pub backup: TableBackup,
}

/// Return how the table with raw ID `id` is backed up (ADR-0045).
#[must_use]
pub const fn table_backup(id: i32) -> TableBackup {
    TableId(id).backup()
}

/// How a table is backed up (ADR-0045).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TableBackup {
    /// With the database: in base backups and the log archive.
    #[default]
    Main,
    /// Apart: in a keyspace of its own, left out of base backups and the
    /// log archive, and exported by `backup_separate`.
    Separate,
}

/// What [`create_index`](crate::catalog::create_index) creates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSpec {
    /// Index name, unique across the database.
    pub name: String,
    /// Name of the indexed table.
    pub table: String,
    /// Indexed columns in key order, with their sort orders.
    pub columns: Vec<(String, SortOrder)>,
    /// Reject rows whose indexed values (all non-NULL) duplicate another row's.
    pub unique: bool,
    /// For a unique index: `true` if keys containing a NULL never conflict
    /// (the SQL default), `false` if NULLs count as equal, as Postgres's
    /// `NULLS NOT DISTINCT`.
    pub nulls_distinct: bool,
}
