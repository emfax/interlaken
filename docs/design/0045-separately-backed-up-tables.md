---
id: 0045
title: Separately Backed-Up Tables
status: implemented  # proposal | accepted | implemented | superseded
tags: [storage, backups, replication, privacy]
feature-flag:
created: 2026-12-13
accepted: 2026-12-14
implemented: 2026-12-14
spec-sections: []
superseded-by:
---

# ADR-0045: Separately Backed-Up Tables

## Status

Implemented (2026-12-14). Revised while building it:
- **§2's routing** is by table ID range in place of a catalog set.
- **§3's snapshots** route each key on install in place of keyspace markers.
- **§4's manifest flag** is `BackupChunks::has_separate`.
- **§5's `add_separate`** is on `Restored` alone. Asked for by Terbo ADR-0036 (protected personal data), whose per-subject keys must be replicated with the rest of the database but kept out of its long-lived backups.

## Summary

A table can be declared **separately backed up** when it is created. Its rows and index entries live in a second versioned keyspace, `separate`, beside `data`. It is replicated by the same Raft log, and transactions span both keyspaces atomically, but backups treat it apart:

- **Main backups leave it out.** `Engine::backup` exports `data` only, and archived log entries have the separate tables' writes stripped before the embedder sees them.
- **It is backed up on its own.** `Engine::backup_separate` exports `separate` only, for the embedder to keep in a chain of its own with its own retention.
- **A restore can add it.** A database restored from a main backup (and replayed to a point in time) can be given a separate backup taken at another moment.

Deleting a row from a separately backed-up table removes it from every backup once the separate chain's retention passes, however long the main backups are kept.

## Context

- **Backups copy everything** (ADR-0038, "Backups"). A base backup exports the whole `data` keyspace, and the archive (ADR-0037, "Archiving") hands over every committed entry. Any row written is in every backup taken after it, for as long as those backups are kept: months, for point-in-time recovery.
- **Some data must disappear sooner.** An embedder that erases data by destroying a key (crypto-shredding) needs the key itself out of long-lived copies. Otherwise every backup older than the erasure can still be decrypted. Terbo ADR-0036 keeps one key per data subject for exactly this.
- **But that data still needs replication and recovery.** Keys that only one node holds are lost with it, and keys never backed up are lost with the cluster, taking every encrypted value with them. The data needs to be replicated like any other table and backed up, just in a chain kept for days, not months.
- **The alternatives cost more:**
  - **A second Raft group** (a second database, or a separate cluster) replicates the data but doubles the membership, certificates, monitoring and recovery an embedder has to run.
  - **An embedder-side store** (object storage, a key-value store) needs its own replication and backups.
  - **Rotating the wrapping key** to make old copies unreadable re-encrypts every live key at each rotation.
- **What makes it tractable:** the data in question is small, changes rarely (rows added once, deleted on erasure), and doesn't need point-in-time recovery of its own. A recent snapshot is enough.

## Decision

### 1. Declaring a table

- **In the Rust API,** `TableSpec` gains `backup: TableBackup`, `Main` by default or `Separate`.
- **As text** (ADR-0043), `create-table` takes `:backup separate`:

  ```lisp
  (create-table subject_keys
    (column subject text) (column version int4) (column wrapped bytea) (column state text)
    (primary-key subject version)
    :backup separate)
  ```

- **It's fixed at creation.** Changing it would leave the table's past rows in whichever backups already hold them, so `alter` refuses it. An embedder that needs it moves rows to a new table.
- **Indexes follow their table:** an index on a separately backed-up table lives in `separate` too.
- **The catalog stays in `data`.** A table's definition isn't the data to keep out, and a main backup restored on its own brings back the table, empty.
- **Foreign keys don't cross.** A foreign key between a main and a separate table is refused (`42P16`): the two restore from different moments (§5), so a reference could dangle with nothing to check it.
- **Entities and policies** (ADR-0020, ADR-0042) may declare separate tables like any other.

### 2. Storage

- **A second versioned keyspace,** `separate`, with the same key encoding, versions, garbage collection and data generations as `data` (ADR-0038 §4). Each generation opens both, so an empty `separate` costs nothing but its name.
- **Routing is by table ID.** A separate table's ID is allocated from its own range, at or above 2^30 (the counter is shared, so IDs never repeat, and main IDs stop below it). Every key starts with its table's ID, so the key alone says which keyspace it belongs to: a write, read or scan of a separate table goes to `separate`, and everything else, the catalog included, to `data`. Replicas applying the log and installing snapshots route the same way, with no catalog to consult. Range reads merge the two keyspaces in key order, and skip one the range can't reach.
- **Transactions span both.** A commit group's writes go into one fjall write batch across both keyspaces, so a transaction touching both commits atomically. Validation, timestamps and conflicts are as they are today.
- **The change log** (ADR-0040) records no writes to separate tables, since change feeds copy rows to where retention can't follow. A feed asking for a separate table is refused (`0A000`).
- **The Raft log and commit log** still hold separate tables' writes until purged, on the replicas' own disks. Live disks are the embedder's to protect, as now; this ADR is about copies made for backup.

### 3. Replication

- **One Raft log,** unchanged. Separate tables replicate exactly as other tables do.
- **Replica snapshots carry both keyspaces** (ADR-0038). The format is unchanged: a snapshot is one stream of versions in key order across both, and the installing replica routes each by its key. It installs both into new generations and switches to them with the one synced `meta` pointer write. A replica that joins, or falls behind, is complete.
- **A replica snapshot isn't a backup.** It is sent replica to replica and never handed to the embedder.

### 4. Backups

- **`Engine::backup`** exports `data` only. `BackupChunks::has_separate` says whether the database held separate tables' data at the backup's commit, so the embedder knows a restore from it may add a separate backup. Storage keeps no manifest; the flag is the embedder's to record with the backup.
- **`Engine::backup_separate`** exports `separate` only, in the same chunked, low-priority, non-blocking way, from its own consistent view, with its last commit timestamp.
- **Archived entries are stripped.** `archive_entries` returns each commit group re-encoded without its writes to separate tables. A group that wrote only to separate tables becomes an empty batch, so indexes stay contiguous. The embedder never receives a separate table's writes through the archive.
- **The schedule and retention are the embedder's.** Interlaken exports, the embedder stores. Separate data typically gets frequent snapshots kept for a short time, and no log archive.

### 5. Restore

- **A main restore** (`begin_restore`, then optionally `Restored::replay` to a commit timestamp) gives a database whose separate tables exist but are empty.
- **`Restored::add_separate`** (after `Restoring::finish_into`, and after any replay) installs a separate backup into it, before it is first opened; `AddingSeparate::finish` closes the database, so no replay follows it. It may be from any moment:
  - **The embedder chooses the moment.** For data that is only added and deleted, like keys, the first separate backup taken at or after the main restore's point holds every row that existed then, minus those deleted since, which should stay deleted.
  - **Consistency across the two isn't promised.** Rows in separate tables are as of their own backup's commit, not the main restore's. Foreign keys can't cross (§1), so nothing in the engine depends on it.
  - **Timestamps:** the restored database's clock starts after the later of the two last commits, so new commits are ordered after both.
- **Without a separate backup** the separate tables stay empty, which is what a restore from beyond the separate chain's retention means.

### 6. Testing

- **Backups:** a main backup of a database with separate tables holds none of their rows or index entries; a separate backup holds only them; both are consistent under concurrent writes to both.
- **Archive:** entries from transactions writing both kinds of table come back without the separate writes; entries writing only separate tables come back empty; a point-in-time replay onto a main restore never creates a separate row.
- **Restore:** a main restore plus a separate backup from a later moment opens, reads both, and commits after both timestamps; a restore without one has empty separate tables.
- **Replication:** a replica built from a snapshot has both keyspaces; a crash mid-install leaves both old generations intact.
- **Transactions:** a transaction writing both commits or aborts as one; conflicts across the keyspaces are detected as within one.
- **Declarations:** `alter` of the backup setting, foreign keys across scopes and change feeds over separate tables are refused.

## Implementation Phases

- [x] **Phase 1: Separate tables and replication**
  - `TableSpec::backup`, `:backup separate`, and the refusals (`alter`, cross-scope foreign keys, change feeds).
  - The `separate` keyspace with generations, routing by table, cross-keyspace commit batches, garbage collection.
  - The change log skipping separate tables.
  - Replica snapshots with both keyspaces, and the two-keyspace install.

  *As built (2026-12-14):*
  - `TableBackup` in storage's catalog and the IR's DDL specs; `TableSpec::backup` defaults to `Main`; `TableDef::backup()` and `catalog::table_backup(id)` read it off the ID. `create-table` takes `:backup separate`, and the printed schema carries it, so dumps recreate it.
  - Routing by ID range (§2, revised): `SEPARATE_TABLE_BASE = 1 << 30`. An `int4` key's second byte is then `0xC0` or more, so `engine::spaces::is_separate` needs only the key's first two bytes. `Spaces::for_key` routes commit groups, log replay, snapshot installs and version removal. `Spaces::range` merges both keyspaces for MVCC scans, GC and exports. `read_many` reads each key from its own keyspace.
  - Each data generation is `data[.N]` with `separate[.N]`, opened together, staged together on install and cleaned up together.
  - `alter` has no form that changes a table's backup setting, so nothing could change it. Foreign keys across the two are refused (`42P16`). Change feeds and subscriptions naming a separate table are refused (`0A000`), and the change log leaves its writes out of every entry.
  - Snapshot exports take the keyspaces to cover (`Sections`). Replica snapshots cover both. Phase 2's backups will cover one each.
  - Tests:
    - `engine::spaces` unit tests: placement, merged reads in both directions, GC across both, and exports and installs of both or one keyspace.
    - `engine/tests/separate_tables.rs`: schema round trip, atomic transactions across both, the refusals, the change log, and conflicts.
- [x] **Phase 2: Backups and restore**
  - `Engine::backup` exporting `data` only, with the manifest flag; `Engine::backup_separate`.
  - Stripped archive entries.
  - `add_separate` on restores, and the clock after both timestamps.
  - The tests in §6.

  *As built (2026-12-14):*
  - `FjallStorage::backup` exports `Sections::Main` and `backup_separate` exports `Sections::Separate`, each from its own consistent view, in the replica snapshot format with no `meta` entries.
  - `BackupChunks::has_separate` stands in for the manifest flag (§4, revised). `Engine::backup_separate` wraps the storage call.
  - `interlaken_storage::strip_separate_writes` re-encodes a commit group without separate writes. A transaction that wrote only separate tables keeps its place with no writes, so replay finds no gap. `ReplicaNode::archive_entries` applies it to every entry it returns.
  - `Restored::add_separate` returns `AddingSeparate`, which has `push` and `finish`.
    - It writes the chunks into the restored generation's `separate` keyspace at their own commit timestamps.
    - It refuses `XX000` (`CorruptMeta`) when separate tables already hold data, when a chunk carries `meta` entries, and when a key isn't a separate table's. A main backup offered as a separate one is refused for that last reason.
    - `finish` sets the last commit, the GC watermark and the change log's floor to the later of the two backups' last commits, syncs, and closes.
  - Tests:
    - `engine/tests/separate_tables.rs`:
      - each backup holds only its own tables' rows;
      - a main restore alone has empty separate tables;
      - adding a later separate backup reads both, and commits follow both;
      - a main backup added as a separate one is refused;
      - both backups are consistent prefixes under concurrent writes.
    - `engine/tests/backups.rs` (`cluster`): archived entries hold no separate write, and replay onto a main backup reaches the last commit with no separate rows.
    - Storage unit tests: stripping, and an interrupted install keeping both keyspaces.

## Consequences

### Positive

- **Data kept out of long backups without a second database.** One Raft group, one membership, one set of certificates.
- **Deleting a row reaches every backup** once the separate chain's retention passes.
- **Replication and transactions are unchanged** for the embedder: separate tables are tables.
- **Physical separation.** The data has its own keyspace, so its compaction, size and disk usage can be watched apart, and it can't leak into a main backup through a missed prefix.

### Negative

- **More engine surface:** a second versioned keyspace through MVCC, garbage collection, routing, snapshots and generations.
- **Commit groups must be re-encoded** for the archive, at some cost per archived entry that touches separate tables.
- **Restores can be inconsistent across the two scopes,** by design. Embedders must choose data for which that's acceptable.
- **No change feed** over separate tables.
- **No point-in-time recovery** of separate tables, only their snapshots.

## Alternatives considered

- **A per-table flag in `data`,** with backups skipping the flagged tables' key prefixes and the archive stripping their writes. Less engine change, since there's no second keyspace, but the separation is logical: one missed prefix in an export or a new export path puts the rows in a long backup. It also leaves replica snapshots and garbage collection untouched, which is simpler. If the second keyspace proves costly in phase 1, this is the fallback, with the same API.
- **A second Raft group** for the data, inside the embedder's process or a companion cluster. Replicated and backed up separately by construction, but twice the cluster to run.
- **Leaving it to the embedder** (object storage, an external key-value store). Needs its own replication and backup, and doesn't commit with the database's transactions.
- **Never backing the data up.** Losing the cluster would lose it, and with it everything it unlocks.

## Open Questions

- **More scopes:** is one separate scope enough, or should scopes be named, each with its own backups? One is enough for Terbo ADR-0036; naming can come later without changing the format's markers.
- **Change feeds:** should a separate table be allowed a feed whose readers promise not to keep copies? Refused for now.

## Future Work

- **Erasure on live disks:** bounding how long deleted rows stay in fjall's tables and the Raft log after a delete, for embedders that need deletion proved on the replicas' disks too.

## References

- ADR-0020 (Cedar policies), ADR-0031 (storage-backed catalog), ADR-0037 (replication with Raft, archiving), ADR-0038 (streaming snapshots, backups), ADR-0040 (change feed), ADR-0042 (namespaces), ADR-0043 (DDL as text)
- Terbo ADR-0022 (backups and point-in-time recovery), Terbo ADR-0036 (protected personal data)
