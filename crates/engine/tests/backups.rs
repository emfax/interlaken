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
