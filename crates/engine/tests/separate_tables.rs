//! Separately backed-up tables (ADR-0045 phase 1): `:backup separate` on
//! create-table, kept by the schema; one transaction writes both kinds;
//! foreign keys don't cross between them; the change log leaves them out.

mod support;

use std::time::Duration;

use interlaken_engine::{ChangeFilter, Engine, Session};
use interlaken_storage::TxnOptions;
use support::session::{admin, create, session};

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
