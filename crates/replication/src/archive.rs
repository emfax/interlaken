//! Archiving the committed log (ADR-0037, "Archiving").
//!
//! An embedder that keeps a replica's committed entries elsewhere, for
//! point-in-time recovery, reads them with [`ReplicaNode::archive_entries`]
//! and then raises this replica's *archive floor*
//! ([`ReplicaNode::set_archive_floor`]): with
//! [`ReplicaConfig::archive_backlog`](crate::ReplicaConfig::archive_backlog)
//! set, purging never removes an entry past the floor, so nothing is purged
//! before it is archived. Reading entries is never in the commit path.
//!
//! - **Each member's floor is its own.** Members purge their own logs, so
//!   an embedder sets the floor on every member (Terbo replicates the
//!   archived position and each node sets its replica's floor).
//! - **The backlog bounds the cost.** If more than the backlog would stay
//!   unarchived, purging goes ahead and records a *gap* at the first
//!   purged entry not archived ([`ArchiveStatus::gap`]), so an archive that
//!   stops can't fill the disk. The embedder starts a new archive from a
//!   fresh base and calls [`ReplicaNode::reset_archive`].
//! - **Entries carry their commit groups** as the storage layer encodes
//!   them, opaque to the embedder: `interlaken_storage::Restored::replay`
//!   applies them to a restored database up to a commit timestamp.
//!   Writes to separately backed-up tables are taken out (ADR-0045 §4).

use interlaken_storage::{Error, Result};

use crate::ReplicaNode;
use crate::transport::Transport;
use crate::types::{Entry, decode, encode};

/// The `meta` key of this replica's archive floor.
pub(crate) const FLOOR: &[u8] = b"raft_archive_floor";
/// The `meta` key of the first entry purged without being archived; 0
/// (or absent) for none.
pub(crate) const GAP: &[u8] = b"raft_archive_gap";

/// A committed log entry, for an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchivedEntry {
    /// Its index.
    pub index: u64,
    /// Its commit group, as the storage layer encodes it; `None` for an
    /// entry without data (a leader's blank entry, a membership change).
    pub batch: Option<Vec<u8>>,
}

/// Where this replica's archiving stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ArchiveStatus {
    /// Whether purging keeps unarchived entries (a backlog is set).
    pub enabled: bool,
    /// The archive floor: entries up to it are archived.
    pub floor: u64,
    /// The first entry purged without being archived, if any.
    pub gap: Option<u64>,
    /// The index before the oldest entry this replica's log holds: entries
    /// up to it were purged, or never here (a replica that joined from a
    /// snapshot). Archiving starts after it.
    pub purged: u64,
    /// The last applied entry's index; 0 if none.
    pub applied: u64,
}

/// Convert an I/O error from encoding to a storage error.
fn corrupt(error: &std::io::Error) -> Error {
    Error::ReplicationUnavailable(format!("archive metadata: {error}"))
}

impl<T: Transport> ReplicaNode<T> {
    /// Read and decode `meta` entry `key`.
    async fn archive_meta<V: for<'de> serde::Deserialize<'de>>(
        &self,
        key: &[u8],
    ) -> Result<Option<V>> {
        self.replica()
            .meta(key.to_vec())
            .await?
            .map(|bytes| decode(&bytes).map_err(|e| corrupt(&e)))
            .transpose()
    }

    /// Return where archiving stands on this replica.
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    pub async fn archive_status(&self) -> Result<ArchiveStatus> {
        let applied = self.status().applied_index.unwrap_or(0);
        // What is on disk counts: Raft's purge may be ahead of it (entries
        // kept for the archive), and a log that began with a snapshot starts
        // past entries it never had.
        let first = self
            .replica()
            .log_bounds()
            .await?
            .map_or(applied + 1, |((first, _), _)| first);
        Ok(ArchiveStatus {
            enabled: self.archive_backlog().is_some(),
            floor: self.archive_meta(FLOOR).await?.unwrap_or(0),
            gap: self.archive_meta::<u64>(GAP).await?.filter(|g| *g > 0),
            purged: first.saturating_sub(1),
            applied,
        })
    }

    /// Return committed entries from index `from`, in order, until they
    /// hold about `max_bytes` of commit groups or reach the last applied
    /// entry. Empty once `from` is past it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ReplicationUnavailable`] if `from` isn't in this
    /// replica's log (purged, or before it joined), or a storage error.
    pub async fn archive_entries(&self, from: u64, max_bytes: usize) -> Result<Vec<ArchivedEntry>> {
        let status = self.archive_status().await?;
        if from <= status.purged {
            return Err(Error::ReplicationUnavailable(format!(
                "log entry {from} isn't in this replica's log, which starts at {}",
                status.purged + 1
            )));
        }
        let mut out = Vec::new();
        let mut bytes = 0;
        let mut next = from;
        while next <= status.applied && bytes < max_bytes {
            let end = (next + 256).min(status.applied + 1);
            for (index, encoded) in self.replica().log_range(next, end).await? {
                let entry: Entry = decode(&encoded).map_err(|e| corrupt(&e))?;
                // Separately backed-up tables' writes stay out of the
                // archive (ADR-0045 §4).
                let batch = match entry.payload {
                    openraft::EntryPayload::Normal(batch) => {
                        Some(interlaken_storage::strip_separate_writes(&batch.0)?)
                    }
                    _ => None,
                };
                bytes += batch.as_ref().map_or(0, Vec::len);
                out.push(ArchivedEntry { index, batch });
                if bytes >= max_bytes {
                    break;
                }
            }
            next = end;
        }
        Ok(out)
    }

    /// Raise this replica's archive floor to `index`: entries up to it are
    /// archived and may be purged, which happens at the next snapshot. A
    /// lower floor is ignored.
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    pub async fn set_archive_floor(&self, index: u64) -> Result<()> {
        let floor: u64 = self.archive_meta(FLOOR).await?.unwrap_or(0);
        if index <= floor {
            return Ok(());
        }
        let encoded = encode(&index).map_err(|e| corrupt(&e))?;
        self.replica()
            .set_meta(vec![(FLOOR.to_vec(), encoded)], true)
            .await
    }

    /// Start archiving afresh at floor `index` after a gap: the floor is set
    /// to `index` (even if lower) and the gap is forgotten.
    ///
    /// # Errors
    ///
    /// Returns a storage error.
    pub async fn reset_archive(&self, index: u64) -> Result<()> {
        let floor = encode(&index).map_err(|e| corrupt(&e))?;
        let gap = encode(&0_u64).map_err(|e| corrupt(&e))?;
        self.replica()
            .set_meta(vec![(FLOOR.to_vec(), floor), (GAP.to_vec(), gap)], true)
            .await
    }
}
