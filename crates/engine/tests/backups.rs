//! Backups (ADR-0038, "Backups"): a backup taken while writes go on holds
//! exactly the data at its timestamp, restores into a new database that
//! opens on its own or bootstraps a new cluster, and a damaged or
//! misplaced restore is refused.

mod support;

use interlaken_engine::files::FileOptions;
use interlaken_engine::policy::{PolicyDocument, PolicyLanguage};
use interlaken_engine::{Engine, EngineError};
use interlaken_ir::interp::Datum;
use support::session::{admin, create_single, options, session, table};

/// Return how many rows `items` has.
async fn count(engine: &Engine) -> usize {
    session(engine, admin())
        .query("(plan (get items))", Vec::new())
        .await
        .unwrap()
        .rows()
        .len()
}

/// Insert items `from..to`, one transaction each.
async fn insert(engine: &Engine, from: i64, to: i64) {
    let mut root = session(engine, admin());
    for id in from..to {
        root.query(
            "(plan (insert items (values (columns a b) (row (param 1 int8) (param 2 text))) (columns id v)))",
            vec![Datum::Int8(id), Datum::Text(format!("item {id} ").repeat(20))],
        )
        .await
        .unwrap();
    }
}

/// Return a source database with 500 items and a 3 MiB file.
async fn source(dir: &std::path::Path) -> Engine {
    let engine = create_single(dir).await;
    let mut root = session(&engine, admin());
    root.create_table(&table("items", &[("id", "int8"), ("v", "text")], &["id"]))
        .await
        .unwrap();
    let id = root
        .submit_policies(
            &PolicyDocument {
                language: PolicyLanguage::Cedar,
                body: "permit (principal is Admin, action, resource);".into(),
            },
            "",
        )
        .await
        .unwrap();
    root.verify_policies(id).await.unwrap();
    root.activate_policies(id, true).await.unwrap();
    root.create_namespace("app", &admin()).await.unwrap();
    root.enable_files("app", &FileOptions::default())
        .await
        .unwrap();
    root.files("app")
        .await
        .unwrap()
        .write("/big", &vec![7u8; 3 << 20])
        .await
        .unwrap();
    insert(&engine, 0, 500).await;
    engine
}

/// Restore `chunks` into `dir` and return its last commit.
async fn restore(
    dir: &std::path::Path,
    chunks: Vec<Vec<u8>>,
) -> Result<interlaken_engine::CommitTs, EngineError> {
    let mut restoring = Engine::begin_restore(dir, &options())?;
    for chunk in chunks {
        restoring.push(chunk).await?;
    }
    Ok(restoring.finish().await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert writes carry on while a backup exports, the backup holds exactly
/// the data at its timestamp, and the restore opens with rows, files and
/// later writes working.
async fn backups_restore_into_new_databases() {
    let dir = tempfile::tempdir().unwrap();
    let engine = source(&dir.path().join("source")).await;
    let mut backup = engine.backup(16 << 10).await.unwrap();
    let at = backup.last_commit();

    // Writers run while the backup exports, a chunk at a time.
    let writer = {
        let engine = engine.clone();
        tokio::spawn(async move { insert(&engine, 500, 700).await })
    };
    let mut chunks = Vec::new();
    while let Some(chunk) = backup.next().await.unwrap() {
        chunks.push(chunk);
        tokio::task::yield_now().await;
    }
    writer.await.unwrap();
    assert!(
        chunks.len() >= 5,
        "exported in several chunks: {}",
        chunks.len()
    );
    assert_eq!(count(&engine).await, 700, "every write committed");

    let restored_dir = dir.path().join("restored");
    assert_eq!(restore(&restored_dir, chunks.clone()).await.unwrap(), at);
    let restored = Engine::open(&restored_dir, options()).await.unwrap();
    assert_eq!(
        count(&restored).await,
        500,
        "the data as of the backup, not the writes after it"
    );
    let mut root = session(&restored, admin());
    assert!(root.files("app").await.unwrap().read("/big").await.unwrap() == vec![7u8; 3 << 20]);
    insert(&restored, 1000, 1010).await;
    assert_eq!(
        count(&restored).await,
        510,
        "the restored database takes writes"
    );
    drop(restored);

    // A restore goes only into an empty directory, and a truncated backup
    // is refused.
    assert!(
        restore(&restored_dir, chunks.clone()).await.is_err(),
        "not over an existing database"
    );
    let mut truncated = chunks.clone();
    truncated.pop();
    assert!(
        restore(&dir.path().join("truncated"), truncated)
            .await
            .is_err(),
        "a backup missing its end"
    );
    let mut damaged = chunks;
    damaged[0].truncate(4);
    assert!(
        restore(&dir.path().join("damaged"), damaged).await.is_err(),
        "a damaged backup"
    );
}

#[cfg(feature = "cluster")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert a restored database bootstraps a new cluster with its data, and
/// commits through it.
async fn restores_bootstrap_clusters() {
    use std::time::Duration;

    use interlaken_net::{ClusterConfig, DEFAULT_SERVER_NAME, TlsConfig};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

    let dir = tempfile::tempdir().unwrap();
    let engine = source(&dir.path().join("source")).await;
    let mut backup = engine.backup(1 << 20).await.unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = backup.next().await.unwrap() {
        chunks.push(chunk);
    }
    let node = dir.path().join("node1");
    restore(&node, chunks).await.unwrap();

    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = params.self_signed(&key).unwrap().pem();
    let issuer = Issuer::new(params, key);
    let node_key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec![DEFAULT_SERVER_NAME.to_owned()])
        .unwrap()
        .signed_by(&node_key, &issuer)
        .unwrap();
    let tls = TlsConfig::new(
        ca.into_bytes(),
        cert.pem().into_bytes(),
        node_key.serialize_pem().into_bytes(),
    );
    let mut config = ClusterConfig::new(1, "127.0.0.1:0".parse().unwrap(), tls);
    config.bootstrap = true;
    config.replica.heartbeat = Duration::from_millis(100);
    config.replica.election_min = Duration::from_millis(500);
    config.replica.election_max = Duration::from_millis(1000);
    let member = Engine::open_cluster(&node, options(), config, None)
        .await
        .unwrap();
    assert_eq!(
        count(&member).await,
        500,
        "the cluster starts from the backup"
    );
    insert(&member, 2000, 2005).await;
    assert_eq!(count(&member).await, 505, "and commits through Raft");
    let status = member.cluster_status().unwrap();
    assert_eq!(status.voters, vec![1], "a new cluster of its own");
}

/// Members of an archiving cluster, built for these tests.
#[cfg(feature = "cluster")]
mod archiving {
    use std::time::Duration;

    use interlaken_engine::Engine;
    use interlaken_net::{ClusterConfig, DEFAULT_SERVER_NAME, TlsConfig};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};

    use super::support::session::{admin, options, session};

    /// Return TLS configurations for `count` nodes, signed by a new CA.
    fn certificates(count: usize) -> Vec<TlsConfig> {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = params.self_signed(&key).unwrap().pem();
        let issuer = Issuer::new(params, key);
        (0..count)
            .map(|_| {
                let key = KeyPair::generate().unwrap();
                let cert = CertificateParams::new(vec![DEFAULT_SERVER_NAME.to_owned()])
                    .unwrap()
                    .signed_by(&key, &issuer)
                    .unwrap();
                TlsConfig::new(
                    ca.clone().into_bytes(),
                    cert.pem().into_bytes(),
                    key.serialize_pem().into_bytes(),
                )
            })
            .collect()
    }

    /// Return a three-member cluster under `dir` that keeps up to
    /// `backlog` unarchived entries and snapshots every 20 entries keeping
    /// none, so purging is tested; members 1 to 3, member 1 bootstrapped.
    pub async fn cluster(dir: &std::path::Path, backlog: u64) -> Vec<Engine> {
        let (members, _) = cluster_with_configs(dir, backlog).await;
        members
    }

    /// As [`cluster`], also returning each member's configuration, to
    /// reopen it.
    pub async fn cluster_with_configs(
        dir: &std::path::Path,
        backlog: u64,
    ) -> (Vec<Engine>, Vec<ClusterConfig>) {
        let mut members = Vec::new();
        let mut configs = Vec::new();
        for (id, tls) in (1..=3).zip(certificates(3)) {
            let mut config = ClusterConfig::new(id, "127.0.0.1:0".parse().unwrap(), tls);
            config.bootstrap = id == 1;
            config.replica.heartbeat = Duration::from_millis(100);
            config.replica.election_min = Duration::from_millis(500);
            config.replica.election_max = Duration::from_millis(1000);
            config.replica.snapshot_every = 20;
            config.replica.logs_kept = 0;
            config.replica.archive_backlog = Some(backlog);
            let path = dir.join(format!("node{id}"));
            std::fs::create_dir_all(&path).unwrap();
            let admin = admin();
            configs.push(config.clone());
            members.push(
                Engine::open_cluster(&path, options(), config, (id == 1).then_some(&admin))
                    .await
                    .unwrap(),
            );
        }
        let mut root = session(&members[0], admin());
        for id in [2, 3] {
            let addr = members[id as usize - 1]
                .cluster()
                .unwrap()
                .local_addr()
                .to_string();
            root.add_member(id, &addr).await.unwrap();
        }
        (members, configs)
    }
}

#[cfg(feature = "cluster")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert a follower's backup plus the entries it archives restores the
/// data as of any commit after the backup, an archive missing an entry is
/// refused, and purging keeps entries past the archive floor.
async fn archived_logs_restore_to_a_commit() {
    let dir = tempfile::tempdir().unwrap();
    let members = archiving::cluster(dir.path(), 1_000_000).await;
    let leader = &members[0];
    let mut root = session(leader, admin());
    root.create_table(&table("items", &[("id", "int8"), ("v", "text")], &["id"]))
        .await
        .unwrap();
    insert(leader, 0, 10).await;
    let follower = &members[2];
    follower
        .wait_visible(leader.visible_ts(), std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let mut backup = follower.backup(1 << 20).await.unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = backup.next().await.unwrap() {
        chunks.push(chunk);
    }
    insert(leader, 10, 30).await;
    let middle = leader.visible_ts();
    insert(leader, 30, 40).await;
    follower
        .wait_visible(leader.visible_ts(), std::time::Duration::from_secs(10))
        .await
        .unwrap();

    // The follower archives everything it applied; nothing was purged, the
    // floor being 0. Raft reports what it applied a moment after the data
    // shows it: wait for that before reading.
    let node = follower.cluster().unwrap().node();
    let target = leader.cluster_status().unwrap().applied_index.unwrap_or(0);
    let mut status = node.archive_status().await.unwrap();
    for _ in 0..100 {
        if status.applied >= target {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        status = node.archive_status().await.unwrap();
    }
    assert!(status.enabled && status.gap.is_none(), "{status:?}");
    let entries = node
        .archive_entries(status.purged + 1, usize::MAX)
        .await
        .unwrap();
    assert!(
        entries.last().unwrap().index >= status.applied,
        "everything applied, and maybe a heartbeat more"
    );
    let batches: Vec<Vec<u8>> = entries.iter().filter_map(|e| e.batch.clone()).collect();

    // Restored to `middle`: the 10 rows backed up and the 20 after them.
    let restore_to = |name: &str, batches: Vec<Vec<u8>>, until| {
        let path = dir.path().join(name);
        let chunks = chunks.clone();
        async move {
            let mut restoring = Engine::begin_restore(&path, &options())?;
            for chunk in chunks {
                restoring.push(chunk).await?;
            }
            let mut restored = restoring.finish_into().await?;
            for batch in batches {
                restored.replay(batch, until).await?;
            }
            restored.close().await?;
            Engine::open(&path, options()).await
        }
    };
    let at_middle = restore_to("middle", batches.clone(), middle).await.unwrap();
    assert_eq!(count(&at_middle).await, 30, "as of the commit asked for");
    assert_eq!(at_middle.visible_ts(), middle);
    drop(at_middle);
    let at_end = restore_to(
        "end",
        batches.clone(),
        interlaken_engine::CommitTs::from_raw(u64::MAX),
    )
    .await
    .unwrap();
    assert_eq!(count(&at_end).await, 40, "everything archived");
    drop(at_end);
    // An archive missing an entry after the backup is refused.
    let data: Vec<usize> = batches.iter().enumerate().map(|(i, _)| i).collect();
    let mut holed = batches.clone();
    holed.remove(data[data.len() - 5]);
    assert!(
        restore_to(
            "holed",
            holed,
            interlaken_engine::CommitTs::from_raw(u64::MAX)
        )
        .await
        .is_err(),
        "a gap"
    );

    // Purging stops at the floor.
    let before = node.archive_status().await.unwrap().purged;
    let floor = before + 5;
    node.set_archive_floor(floor).await.unwrap();
    // Raising the floor allows purging; the next snapshot (every 20
    // entries here) purges, in the background.
    insert(leader, 100, 125).await;
    let mut status = node.archive_status().await.unwrap();
    for _ in 0..100 {
        if status.purged > before {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        status = node.archive_status().await.unwrap();
    }
    assert_eq!(
        (status.floor, status.purged, status.gap),
        (floor, floor, None),
        "{status:?}"
    );
    node.set_archive_floor(floor - 2).await.unwrap();
    assert_eq!(
        node.archive_status().await.unwrap().floor,
        floor,
        "a floor never goes down"
    );
    assert!(
        node.archive_entries(floor - 1, usize::MAX).await.is_err(),
        "purged entries can't be read"
    );
    assert_eq!(
        node.archive_entries(floor + 1, usize::MAX)
            .await
            .unwrap()
            .first()
            .unwrap()
            .index,
        floor + 1
    );
}

#[cfg(feature = "cluster")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert archived entries carry no writes to separately backed-up tables
/// (ADR-0045 §4): a transaction writing only them archives as an empty
/// one, so a replay onto a main backup still reaches every commit, and
/// never creates a separate row.
async fn archives_leave_separate_tables_out() {
    let dir = tempfile::tempdir().unwrap();
    let members = archiving::cluster(dir.path(), 1_000_000).await;
    let leader = &members[0];
    let mut root = session(leader, admin());
    root.execute_script(
        "(create-table items (column id int8) (column v text) (primary-key id))
         (create-table secrets (column id int8) (column v text) (primary-key id) :backup separate)",
    )
    .await
    .unwrap();
    let follower = &members[2];
    follower
        .wait_visible(leader.visible_ts(), std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let mut backup = follower.backup(1 << 20).await.unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = backup.next().await.unwrap() {
        chunks.push(chunk);
    }
    let write = |table: &str, id: i64| {
        format!("(plan (insert {table} (values (columns a b) (row {id} \"SECRET-{table}-{id}\")) (columns id v)))")
    };
    for id in 0..5 {
        root.begin(interlaken_storage::TxnOptions::default()).await.unwrap();
        root.query(&write("items", id), Vec::new()).await.unwrap();
        root.query(&write("secrets", id), Vec::new()).await.unwrap();
        root.commit().await.unwrap();
        root.query(&write("secrets", id + 100), Vec::new()).await.unwrap();
    }
    let last = leader.visible_ts();
    follower
        .wait_visible(last, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let node = follower.cluster().unwrap().node();
    let target = leader.cluster_status().unwrap().applied_index.unwrap_or(0);
    let mut status = node.archive_status().await.unwrap();
    for _ in 0..100 {
        if status.applied >= target {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        status = node.archive_status().await.unwrap();
    }
    let batches: Vec<Vec<u8>> = node
        .archive_entries(status.purged + 1, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| e.batch)
        .collect();
    let archived = batches.concat();
    let has = |text: &str| archived.windows(text.len()).any(|w| w == text.as_bytes());
    assert!(has("SECRET-items-4"), "main writes are archived");
    assert!(!has("SECRET-secrets"), "separate writes aren't");

    let path = dir.path().join("restored");
    let mut restoring = Engine::begin_restore(&path, &options()).unwrap();
    for chunk in chunks {
        restoring.push(chunk).await.unwrap();
    }
    let mut restored = restoring.finish_into().await.unwrap();
    for batch in batches {
        restored.replay(batch, interlaken_engine::CommitTs::from_raw(u64::MAX)).await.unwrap();
    }
    assert_eq!(restored.close().await.unwrap(), last, "every commit, none missing");
    let restored = Engine::open(&path, options()).await.unwrap();
    assert_eq!(count(&restored).await, 5);
    let secrets = session(&restored, admin())
        .query("(plan (get secrets))", Vec::new())
        .await
        .unwrap();
    assert_eq!(secrets.row_count(), 0);
}

#[cfg(feature = "cluster")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert an archive further behind than the backlog doesn't stop purging:
/// the gap is recorded, and resetting the archive forgets it.
async fn archive_backlogs_are_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let members = archiving::cluster(dir.path(), 5).await;
    let leader = &members[0];
    let mut root = session(leader, admin());
    root.create_table(&table("items", &[("id", "int8"), ("v", "text")], &["id"]))
        .await
        .unwrap();
    insert(leader, 0, 30).await;
    let follower = &members[2];
    follower
        .wait_visible(leader.visible_ts(), std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let node = follower.cluster().unwrap().node();
    node.compact().await.unwrap();
    let mut status = node.archive_status().await.unwrap();
    for _ in 0..100 {
        if status.gap.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        status = node.archive_status().await.unwrap();
    }
    assert_eq!(
        status.gap,
        Some(1),
        "purged past an archive at floor 0: {status:?}"
    );
    assert!(status.purged > 5, "{status:?}");
    node.reset_archive(status.purged).await.unwrap();
    let status = node.archive_status().await.unwrap();
    assert_eq!(
        (status.floor, status.gap),
        (status.purged, None),
        "{status:?}"
    );
}

#[cfg(feature = "cluster")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert a member whose purges the archive floor held back restarts and
/// catches up: Raft's record of what it purged stays consistent with the
/// log it reads, even for a member that joined from a snapshot.
async fn held_back_members_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (mut members, configs) = archiving::cluster_with_configs(dir.path(), 1_000_000).await;
    let leader = members[0].clone();
    let mut root = session(&leader, admin());
    root.create_table(&table("items", &[("id", "int8"), ("v", "text")], &["id"]))
        .await
        .unwrap();
    // Snapshots every 20 entries ask to purge; the floor (0) holds it back.
    insert(&leader, 0, 50).await;
    members[2]
        .wait_visible(leader.visible_ts(), std::time::Duration::from_secs(10))
        .await
        .unwrap();
    let held = members[2]
        .cluster()
        .unwrap()
        .node()
        .archive_status()
        .await
        .unwrap();
    assert_eq!(held.floor, 0);
    // Restart member 3 on the same address.
    let address = members[2].cluster().unwrap().local_addr();
    let third = members.pop().unwrap();
    third.cluster().unwrap().shutdown().await;
    drop(third);
    let mut config = configs[2].clone();
    config.listen = address;
    // The old listener takes a moment to let go of the address.
    let mut reopened = None;
    for _ in 0..50 {
        match Engine::open_cluster(dir.path().join("node3"), options(), config.clone(), None).await
        {
            Ok(engine) => {
                reopened = Some(engine);
                break;
            }
            Err(e) if e.to_string().contains("Address already in use") => {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await
            }
            Err(e) => panic!("a held-back member restarts: {e}"),
        }
    }
    let reopened = reopened.expect("the address frees up");
    insert(&leader, 50, 55).await;
    reopened
        .wait_visible(leader.visible_ts(), std::time::Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(count(&reopened).await, 55, "and catches up");
    let status = reopened
        .cluster()
        .unwrap()
        .node()
        .archive_status()
        .await
        .unwrap();
    assert!(
        node_entries_readable(&reopened, status.purged + 1).await,
        "{status:?}"
    );
}

/// Return whether `engine`'s replica can read its log from `from`.
#[cfg(feature = "cluster")]
async fn node_entries_readable(engine: &Engine, from: u64) -> bool {
    engine
        .cluster()
        .unwrap()
        .node()
        .archive_entries(from, usize::MAX)
        .await
        .is_ok()
}
