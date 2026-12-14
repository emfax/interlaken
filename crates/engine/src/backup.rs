//! Backups through the engine (ADR-0038, "Backups"): a snapshot of the
//! current data to store elsewhere, and a new database made from one.
//!
//! [`Engine::backup`] works on any database, a cluster member included
//! (prefer a follower, to keep the export's reads off the leader). It
//! never blocks writers: see [`interlaken_storage::BackupChunks`].
//! [`Engine::begin_restore`] fills a new directory, which then opens with
//! [`Engine::open`], or bootstraps a new cluster with
//! `Engine::open_cluster`: a backup carries no replica state, so the
//! restored database is nobody's member until it is opened.
//!
//! Separately backed-up tables (ADR-0045) are left out of
//! [`Engine::backup`] and exported alone by [`Engine::backup_separate`]; a
//! restore adds one with [`Restored::add_separate`].

use std::path::Path;

pub use interlaken_storage::{AddingSeparate, BackupChunks, Restored, Restoring};

use crate::{Engine, EngineError, EngineOptions};

impl Engine {
    /// Capture the data as of the last commit for a backup, exported in
    /// chunks of about `chunk_bytes` at low priority, leaving out
    /// separately backed-up tables' rows.
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    pub async fn backup(&self, chunk_bytes: usize) -> Result<BackupChunks, EngineError> {
        Ok(self.storage().backup(chunk_bytes).await?)
    }

    /// Capture separately backed-up tables' data, and only theirs, as of
    /// the last commit, for a backup kept apart (ADR-0045 §4).
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    pub async fn backup_separate(&self, chunk_bytes: usize) -> Result<BackupChunks, EngineError> {
        Ok(self.storage().backup_separate(chunk_bytes).await?)
    }

    /// Create a database in `path`, which must be missing or empty, to
    /// restore a backup into: push its chunks in order, then
    /// [`Restoring::finish`] and open the directory.
    ///
    /// This calls the storage layer synchronously, like [`Engine::open`].
    ///
    /// # Errors
    ///
    /// Returns a storage error, or `XX001` if `path` isn't empty.
    pub fn begin_restore(
        path: impl AsRef<Path>,
        options: &EngineOptions,
    ) -> Result<Restoring, EngineError> {
        Ok(interlaken_storage::FjallStorage::begin_restore(
            path,
            options.storage.clone(),
        )?)
    }
}
