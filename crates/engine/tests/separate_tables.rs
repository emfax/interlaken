//! Separately backed-up tables (ADR-0045): `:backup separate` on
//! create-table, kept by the schema; one transaction writes both kinds;
//! foreign keys don't cross between them; the change log leaves them out;
//! main backups leave them out, separate backups hold only them, and a
//! restore adds a separate backup from another moment.

mod support;

use std::time::Duration;

use interlaken_engine::backup::BackupChunks;
use interlaken_engine::{ChangeFilter, CommitTs, Engine, EngineError, Session};
use interlaken_ir::interp::Datum;
use interlaken_storage::TxnOptions;
use support::session::{admin, create, create_single, options, session};

/// The schema: a main table and two separately backed-up ones.
const SCHEMA: &str = r"
(create-table accounts (column id int8) (column name text) (primary-key id))
(create-table keys (column id int8) (column secret text) (primary-key id) :backup separate)
(create-table key_uses (column id int8) (column key int8) (primary-key id) :backup separate)
";

/// Create the schema in a new database.
async fn database(dir: &std::path::Path) -> (Engine, Session) {
    let engine = create(dir).await;
    let mut root = session(&engine, admin());
    root.execute_script(SCHEMA).await.unwrap();
    (engine, root)
}

/// Run `statement` as the administrator.
async fn run(root: &mut Session, statement: &str) {
    root.query(statement, Vec::new()).await.unwrap();
}

/// Return how many rows `table` holds.
async fn count(root: &mut Session, table: &str) -> usize {
    root.query(&format!("(plan (get {table}))"), Vec::new())
        .await
        .unwrap()
        .row_count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert the setting prints with the schema, which recreates it.
async fn the_schema_keeps_the_setting() {
    let dir = tempfile::tempdir().unwrap();
    let (_engine, mut root) = database(dir.path()).await;
    let schema = root.schema_text().await.unwrap();
    assert!(schema.contains("(create-table keys :backup separate"), "{schema}");
    assert!(schema.contains("(create-table key_uses :backup separate"), "{schema}");
    assert!(
        schema.contains("(create-table accounts (column id int8) (column name text) (primary-key id))"),
        "{schema}"
    );

    let copy_dir = tempfile::tempdir().unwrap();
    let copy_engine = create(copy_dir.path()).await;
    let mut copy = session(&copy_engine, admin());
    copy.execute_script(&schema).await.unwrap();
    assert_eq!(copy.schema_text().await.unwrap(), schema);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert one transaction writes both kinds of table, all or nothing.
async fn transactions_span_both() {
    let dir = tempfile::tempdir().unwrap();
    let (_engine, mut root) = database(dir.path()).await;

    root.begin(TxnOptions::default()).await.unwrap();
    run(&mut root, "(plan (insert accounts (values (columns a b) (row 1 \"ada\")) (columns id name)))").await;
    run(&mut root, "(plan (insert keys (values (columns a b) (row 1 \"k1\")) (columns id secret)))").await;
    root.rollback().unwrap();
    assert_eq!((count(&mut root, "accounts").await, count(&mut root, "keys").await), (0, 0));

    root.begin(TxnOptions::default()).await.unwrap();
    run(&mut root, "(plan (insert accounts (values (columns a b) (row 1 \"ada\")) (columns id name)))").await;
    run(&mut root, "(plan (insert keys (values (columns a b) (row 1 \"k1\")) (columns id secret)))").await;
    root.commit().await.unwrap();
    assert_eq!((count(&mut root, "accounts").await, count(&mut root, "keys").await), (1, 1));

    run(&mut root, "(plan (update keys (filter (get keys) (= id 1)) (set secret \"k2\")))").await;
    run(&mut root, "(plan (delete accounts (filter (get accounts) (= id 1))))").await;
    assert_eq!((count(&mut root, "accounts").await, count(&mut root, "keys").await), (0, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert foreign keys join tables of one kind only, since the kinds
/// restore from different moments.
async fn foreign_keys_stay_on_one_side() {
    let dir = tempfile::tempdir().unwrap();
    let (_engine, mut root) = database(dir.path()).await;
    for (from, to) in [("keys", "accounts"), ("accounts", "keys")] {
        let error = root
            .execute_script(&format!(
                "(create-foreign-key fk_{from} :table {from} (columns id) (references {to} id))"
            ))
            .await
            .unwrap_err();
        assert_eq!(error.sqlstate(), "42P16", "{error}");
        assert!(error.to_string().contains("separately backed-up"), "{error}");
    }
    root.execute_script(
        "(create-index key_uses_key :table key_uses key)
         (create-foreign-key fk_uses :table key_uses (columns key) (references keys id))",
    )
        .await
        .unwrap();
}

#[test]
/// Assert a feed waits after a commit that wrote only separate tables, and
/// then delivers the next main one. It runs on a thread of its own: a feed
/// that spins never yields, so no timeout inside its runtime would fire.
fn feeds_wait_after_separate_commits() {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let (engine, mut root) = database(dir.path()).await;
            let mut feed = engine.changes(ChangeFilter::tables(["accounts"]), None).await.unwrap();
            put(&mut root, "keys", 1).await;
            let waited = tokio::time::timeout(Duration::from_millis(200), feed.next()).await;
            assert!(waited.is_err(), "nothing the feed follows changed");
            assert_eq!(feed.position(), engine.storage().visible_ts(), "the commit was passed over");
            put(&mut root, "accounts", 2).await;
            let batch = feed.next().await.unwrap().unwrap();
            assert_eq!(batch.changes.len(), 1);
            done.send(()).unwrap();
        });
    });
    finished.recv_timeout(Duration::from_secs(20)).expect("the feed waits rather than spins");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert the change log leaves separate tables out, and feeds and
/// subscriptions over one are refused.
async fn changes_leave_them_out() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut root) = database(dir.path()).await;
    let start = engine.storage().visible_ts();

    for name in ["keys", "key_uses"] {
        let error = engine.changes(ChangeFilter::tables([name]), None).await.unwrap_err();
        assert_eq!(error.sqlstate(), "0A000", "{error}");
        let error = root.subscribe(name, None).await.unwrap_err();
        assert_eq!(error.sqlstate(), "0A000", "{error}");
    }

    run(&mut root, "(plan (insert keys (values (columns a b) (row 1 \"k1\")) (columns id secret)))").await;
    run(&mut root, "(plan (insert accounts (values (columns a b) (row 1 \"ada\")) (columns id name)))").await;
    root.begin(TxnOptions::default()).await.unwrap();
    run(&mut root, "(plan (insert keys (values (columns a b) (row 2 \"k2\")) (columns id secret)))").await;
    run(&mut root, "(plan (insert accounts (values (columns a b) (row 2 \"bo\")) (columns id name)))").await;
    root.commit().await.unwrap();

    let mut all = engine.changes(ChangeFilter::all(), Some(start)).await.unwrap();
    let mut seen = Vec::new();
    for _ in 0..2 {
        let batch = tokio::time::timeout(Duration::from_secs(5), all.next())
            .await
            .expect("a batch within 5 seconds")
            .expect("the feed continues")
            .unwrap();
        seen.extend(batch.changes.into_iter().map(|c| c.table));
    }
    assert_eq!(seen, ["accounts", "accounts"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert two transactions writing one separate row conflict as they
/// would over a main table's.
async fn conflicts_are_detected() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut root) = database(dir.path()).await;
    run(&mut root, "(plan (insert keys (values (columns a b) (row 1 \"k1\")) (columns id secret)))").await;
    let mut other = session(&engine, admin());
    root.begin(TxnOptions::default()).await.unwrap();
    other.begin(TxnOptions::default()).await.unwrap();
    run(&mut root, "(plan (update keys (filter (get keys) (= id 1)) (set secret \"a\")))").await;
    run(&mut root, "(plan (insert accounts (values (columns a b) (row 9 \"x\")) (columns id name)))").await;
    run(&mut other, "(plan (update keys (filter (get keys) (= id 1)) (set secret \"b\")))").await;
    root.commit().await.unwrap();
    let error = other.commit().await.unwrap_err();
    assert_eq!(error.sqlstate(), "40001", "{error}");
}

/// Insert `id` into `table`, which has an int8 key and a text column.
async fn put(root: &mut Session, table: &str, id: i64) {
    root.query(
        &format!("(plan (insert {table} (values (columns a b) (row (param 1 int8) (param 2 text))) (columns id {})))",
            if table == "accounts" { "name" } else { "secret" }),
        vec![Datum::Int8(id), Datum::Text(format!("{table} {id}"))],
    )
    .await
    .unwrap();
}

/// Return the keys `table` holds, in order.
async fn ids(engine: &Engine, table: &str) -> Vec<i64> {
    let rows = session(engine, admin())
        .query(&format!("(plan (get {table}))"), Vec::new())
        .await
        .unwrap()
        .rows();
    let mut ids: Vec<i64> = rows
        .iter()
        .map(|row| match row[0] {
            Datum::Int8(id) => id,
            ref other => panic!("{other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// Return every chunk of `backup`.
async fn chunks(mut backup: BackupChunks) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = backup.next().await.unwrap() {
        out.push(chunk);
    }
    out
}

/// Restore `main` into `dir`, adding `separate` if given, and open it.
async fn restore(
    dir: &std::path::Path,
    main: &[Vec<u8>],
    separate: Option<&[Vec<u8>]>,
) -> Result<(CommitTs, Engine), EngineError> {
    let mut restoring = Engine::begin_restore(dir, &options())?;
    for chunk in main {
        restoring.push(chunk.clone()).await?;
    }
    let restored = restoring.finish_into().await?;
    let last = match separate {
        None => restored.close().await?,
        Some(chunks) => {
            let mut adding = restored.add_separate().await?;
            for chunk in chunks {
                adding.push(chunk.clone()).await?;
            }
            adding.finish().await?
        }
    };
    Ok((last, Engine::open(dir, options()).await?))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert a main backup leaves separate tables' rows out, a separate one
/// from a later moment adds them as of its own commit, and the restored
/// database commits after both.
async fn backups_keep_them_apart() {
    let dir = tempfile::tempdir().unwrap();
    let engine = create_single(&dir.path().join("source")).await;
    let mut root = session(&engine, admin());
    root.execute_script(SCHEMA).await.unwrap();
    for id in 1..=3 {
        put(&mut root, "accounts", id).await;
        put(&mut root, "keys", id).await;
    }
    let backup = engine.backup(1 << 10).await.unwrap();
    assert!(backup.has_separate());
    let main_last = backup.last_commit();
    let main = chunks(backup).await;

    // Later: a key erased, one added, an account added.
    run(&mut root, "(plan (delete keys (filter (get keys) (= id 2))))").await;
    put(&mut root, "keys", 4).await;
    put(&mut root, "accounts", 4).await;
    let backup = engine.backup_separate(1 << 10).await.unwrap();
    let separate_last = backup.last_commit();
    assert!(separate_last > main_last);
    let separate = chunks(backup).await;
    let main_bytes = main.concat();
    let separate_bytes = separate.concat();
    for id in 1..=3 {
        let secret = format!("keys {id}");
        let name = format!("accounts {id}");
        let has = |bytes: &[u8], text: &str| bytes.windows(text.len()).any(|w| w == text.as_bytes());
        assert!(!has(&main_bytes, &secret), "the main backup holds no key");
        assert!(has(&main_bytes, &name));
        assert!(!has(&separate_bytes, &name), "the separate backup holds no account");
    }

    // A main restore alone: the separate tables exist, empty.
    let (last, alone) = restore(&dir.path().join("alone"), &main, None).await.unwrap();
    assert_eq!(last, main_last);
    assert_eq!(ids(&alone, "accounts").await, [1, 2, 3]);
    assert!(ids(&alone, "keys").await.is_empty());
    drop(alone);

    // With the separate backup: keys as of its commit, accounts as of the
    // main backup's, and the clock after both.
    let (last, both) = restore(&dir.path().join("both"), &main, Some(&separate)).await.unwrap();
    assert_eq!(last, separate_last);
    assert_eq!(both.visible_ts(), separate_last);
    assert_eq!(ids(&both, "accounts").await, [1, 2, 3]);
    assert_eq!(ids(&both, "keys").await, [1, 3, 4]);
    let mut writer = session(&both, admin());
    let committed = writer
        .query("(plan (insert accounts (values (columns a b) (row 9 \"x\")) (columns id name)))", Vec::new())
        .await
        .unwrap()
        .commit_ts
        .unwrap();
    assert!(committed > separate_last);
    put(&mut writer, "keys", 2).await;
    assert_eq!(ids(&both, "keys").await, [1, 2, 3, 4]);
    drop(both);

    // A main backup isn't a separate one.
    let Err(error) = restore(&dir.path().join("wrong"), &main, Some(&main)).await else {
        panic!("a main backup was added as a separate one");
    };
    assert_eq!(error.sqlstate(), "XX000", "{error}");
    assert!(error.to_string().contains("only separate tables' keys"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
/// Assert both backups are consistent while transactions write both kinds
/// of table: each holds a whole prefix of the transactions.
async fn backups_are_consistent_under_writes() {
    let dir = tempfile::tempdir().unwrap();
    let engine = create_single(&dir.path().join("source")).await;
    let mut root = session(&engine, admin());
    root.execute_script(SCHEMA).await.unwrap();
    let writer = {
        let engine = engine.clone();
        tokio::spawn(async move {
            let mut s = session(&engine, admin());
            for id in 0..300 {
                s.begin(TxnOptions::default()).await.unwrap();
                put(&mut s, "accounts", id).await;
                put(&mut s, "keys", id).await;
                s.commit().await.unwrap();
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    let main = chunks(engine.backup(256).await.unwrap()).await;
    let separate = chunks(engine.backup_separate(256).await.unwrap()).await;
    writer.await.unwrap();

    let (_, restored) = restore(&dir.path().join("restored"), &main, Some(&separate)).await.unwrap();
    let (accounts, keys) = (ids(&restored, "accounts").await, ids(&restored, "keys").await);
    assert_eq!(accounts, (0..accounts.len() as i64).collect::<Vec<_>>(), "a whole prefix");
    assert_eq!(keys, (0..keys.len() as i64).collect::<Vec<_>>(), "a whole prefix");
    assert!(keys.len() >= accounts.len(), "the separate backup was taken later");
}
