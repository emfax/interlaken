//! Backups: a snapshot of the current data for storing elsewhere, and a
//! new database made from one (ADR-0038, "Backups").
//!
//! - **[`FjallStorage::backup`]** captures a consistent view of the data
//!   at the last commit and exports it a chunk at a time, in the snapshot
//!   format replicas exchange, without the replica's own `meta` entries
//!   (Raft's vote, log position and membership). Taking the view is one
//!   quick read; each chunk is exported only when asked for, as a
//!   low-priority job, so normal reads, commits and applies queued behind
//!   it run first, and a slow consumer slows only the backup. Writers
//!   never wait for it. While the view is open it holds back compaction of
//!   versions it can see, so disk grows by what changes meanwhile.
//! - **[`FjallStorage::begin_restore`]** creates a database in a new
//!   directory and stages pushed chunks into it; [`Restoring::finish`]
//!   checks the snapshot ended properly and switches to it atomically. The
//!   directory then opens as a single-node database, or bootstraps a new
//!   cluster: it carries no replica state of the source.

use std::path::Path;
use std::sync::Arc;

use crate::engine::{Engine, ExportCursor, Staging};
use crate::pool::StoragePool;
use crate::{Error, FjallStorage, Result, StorageOptions, Timestamp};

/// A backup being exported ([`FjallStorage::backup`]).
pub struct BackupChunks {
    /// Runs the export off the async threads.
    pool: Arc<StoragePool>,
    /// fjall's consistent view.
    view: fjall::Snapshot,
    /// The data generation the view is of.
    data: fjall::Keyspace,
    /// Roughly how many bytes each chunk holds.
    budget: usize,
    /// Where the next chunk resumes, or `None` once the last was returned.
    cursor: Option<ExportCursor>,
    /// The last commit the backup holds.
    last: Timestamp,
}

impl std::fmt::Debug for BackupChunks {
    /// Render its timestamp and whether chunks remain.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupChunks")
            .field("last", &self.last)
            .field("done", &self.cursor.is_none())
            .finish_non_exhaustive()
    }
}

impl BackupChunks {
    /// Return the last commit the backup holds: it is consistent at this
    /// timestamp.
    #[must_use]
    pub fn last_commit(&self) -> Timestamp {
        self.last
    }

    /// Export and return the next chunk, or `None` after the last.
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let Some(cursor) = self.cursor.take() else {
            return Ok(None);
        };
        let (view, data, budget) = (self.view.clone(), self.data.clone(), self.budget);
        let (chunk, rest) = self
            .pool
            .run_low(move |engine: &Engine| engine.export_chunk(&view, &data, &[], cursor, budget))
            .await??;
        self.cursor = rest;
        Ok(Some(chunk))
    }
}

/// A database being restored from a backup ([`FjallStorage::begin_restore`]).
pub struct Restoring {
    /// The new database.
    storage: FjallStorage,
    /// The generation being filled; taken while a chunk is written.
    staging: Option<Staging>,
}

impl std::fmt::Debug for Restoring {
    /// Render the restore opaquely.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Restoring").finish_non_exhaustive()
    }
}

impl Restoring {
    /// Take the staging state out, failing if an earlier chunk failed.
    fn take(&mut self) -> Result<Staging> {
        self.staging
            .take()
            .ok_or(Error::CorruptMeta("an earlier backup chunk failed"))
    }

    /// Decode, check and write the next chunk.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptMeta`] for a malformed backup, or a storage
    /// error; the restore can then only be abandoned.
    pub async fn push(&mut self, chunk: Vec<u8>) -> Result<()> {
        let mut staging = self.take()?;
        let staging = self
            .storage
            .shared
            .pool
            .run(move |engine: &Engine| {
                engine.stage_chunk(&mut staging, &chunk)?;
                Ok::<_, Error>(staging)
            })
            .await??;
        self.staging = Some(staging);
        Ok(())
    }

    /// Check the backup ended properly, switch the new database to it, and
    /// close the database. Returns the last commit it holds.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptMeta`] if it ended early, or a storage error.
    pub async fn finish(mut self) -> Result<Timestamp> {
        let staging = self.take()?;
        self.storage
            .shared
            .pool
            .run(move |engine: &Engine| {
                let staged = engine.finish_staging(staging)?;
                engine.switch_to(staged)
            })
            .await?
    }
}

impl FjallStorage {
    /// Capture the data as of the last commit for a backup, to be exported
    /// in chunks of about `chunk_bytes` (see the module documentation).
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    ///
    /// # Examples
    ///
    /// ```
    /// use interlaken_storage::{FjallStorage, StorageOptions};
    ///
    /// # tokio::runtime::Runtime::new()?.block_on(async {
    /// let source = tempfile::tempdir()?;
    /// let storage = FjallStorage::open(source.path(), StorageOptions::default())?;
    /// let mut backup = storage.backup(1 << 20).await?;
    /// let target = tempfile::tempdir()?.path().join("restored");
    /// let mut restoring = FjallStorage::begin_restore(&target, StorageOptions::default())?;
    /// while let Some(chunk) = backup.next().await? {
    ///     restoring.push(chunk).await?;
    /// }
    /// assert_eq!(restoring.finish().await?, backup.last_commit());
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// # })?;
    /// # Ok::<_, Box<dyn std::error::Error>>(())
    /// ```
    pub async fn backup(&self, chunk_bytes: usize) -> Result<BackupChunks> {
        let pool = Arc::clone(&self.shared.pool);
        let (view, data, last) = pool
            .run(|engine: &Engine| {
                let (view, data) = engine.view();
                let last = engine.view_last_commit(&view)?;
                Ok::<_, Error>((view, data, last))
            })
            .await??;
        Ok(BackupChunks {
            pool,
            view,
            data,
            budget: chunk_bytes.max(1),
            cursor: Some(ExportCursor::default()),
            last,
        })
    }

    /// Create a database in `path`, which must be missing or empty, to
    /// restore a backup into (see the module documentation).
    ///
    /// This calls fjall synchronously, like [`FjallStorage::open`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptMeta`] if `path` holds anything, or a storage
    /// error.
    pub fn begin_restore(path: impl AsRef<Path>, options: StorageOptions) -> Result<Restoring> {
        let path = path.as_ref();
        if std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some()) {
            return Err(Error::CorruptMeta(
                "a backup restores only into an empty directory",
            ));
        }
        let storage = Self::open(path, options)?;
        let staging = storage
            .shared
            .pool
            .run_low_blocking(Engine::begin_staging)??;
        Ok(Restoring {
            storage,
            staging: Some(staging),
        })
    }
}
