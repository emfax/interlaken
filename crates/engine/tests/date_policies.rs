//! Cedar policies over `date` columns: the schema gives them Cedar's
//! `datetime` type, and conditions compare them with each other and with
//! `datetime("YYYY-MM-DD")` literals, for reads (lowered to filters) and
//! for inserts (evaluated over the new row). A time of day, which a date
//! column can't hold, fails closed.

mod support;

use interlaken_engine::catalog::{AttributeSpec, EntitySpec};
use interlaken_engine::policy::{PolicyDocument, PolicyLanguage};
use interlaken_engine::{Engine, Session};
use interlaken_ir::security::EntityUid;
use support::session::{admin, create, session, table};

/// Return user `n`.
fn user(n: i64) -> EntityUid {
    EntityUid::long("User", n)
}

/// Propose, verify and activate Cedar `body` as the baseline.
async fn baseline(root: &mut Session, body: &str) -> Result<i64, interlaken_engine::EngineError> {
    let id = root
        .submit_policies(
            &PolicyDocument {
                language: PolicyLanguage::Cedar,
                body: body.into(),
            },
            "",
        )
        .await?;
    root.verify_policies(id).await?;
    root.activate_policies(id, true).await
}

/// Users 1 and 2 (`User`, hired on 2027-02-01 and 2026-01-01); `changes`
/// (id, owner, effective, approved) with entity `Change`; `records` (id,
/// change, effective) with entity `Record`, empty; changes 1 to 3, owned by
/// user 1:
///
/// | id | effective  | approved   |
/// | -- | ---------- | ---------- |
/// | 1  | 2027-01-01 | 2027-01-01 |
/// | 2  | 2027-06-01 | 2027-05-01 |
/// | 3  | 2026-12-31 | 2026-12-31 |
async fn database(dir: &std::path::Path) -> (Engine, Session) {
    let engine = create(dir).await;
    let mut root = session(&engine, admin());
    root.create_table(&table(
        "users",
        &[("id", "int8"), ("hired", "date")],
        &["id"],
    ))
    .await
    .unwrap();
    root.create_table(&table(
        "records",
        &[("id", "int8"), ("change", "int8"), ("effective", "date")],
        &["id"],
    ))
    .await
    .unwrap();
    root.create_table(&table(
        "changes",
        &[
            ("id", "int8"),
            ("owner", "int8"),
            ("effective", "date"),
            ("approved", "date"),
        ],
        &["id"],
    ))
    .await
    .unwrap();
    for statement in [
        r#"(plan (insert users (values (columns a b) (row 1 (date "2027-02-01")) (row 2 (date "2026-01-01"))) (columns id hired)))"#,
        r#"(plan (insert changes (values (columns a b c d)
            (row 1 1 (date "2027-01-01") (date "2027-01-01"))
            (row 2 1 (date "2027-06-01") (date "2027-05-01"))
            (row 3 1 (date "2026-12-31") (date "2026-12-31"))) (columns id owner effective approved)))"#,
    ] {
        root.query(statement, Vec::new()).await.unwrap();
    }
    root.declare_entity(&EntitySpec {
        name: "User".into(),
        table: "users".into(),
        key: "id".into(),
        attributes: vec![AttributeSpec::new("hired")],
    })
    .await
    .unwrap();
    root.declare_entity(&EntitySpec {
        name: "Change".into(),
        table: "changes".into(),
        key: "id".into(),
        attributes: vec![
            AttributeSpec::reference("owner", "owner", "User"),
            AttributeSpec::new("effective"),
            AttributeSpec::new("approved"),
        ],
    })
    .await
    .unwrap();
    root.declare_entity(&EntitySpec {
        name: "Record".into(),
        table: "records".into(),
        key: "id".into(),
        attributes: vec![
            AttributeSpec::reference("change", "change", "Change"),
            AttributeSpec::new("effective"),
        ],
    })
    .await
    .unwrap();
    (engine, root)
}

/// Return the ids of the changes `who` reads.
async fn ids(engine: &Engine, who: EntityUid) -> Vec<String> {
    let rows = session(engine, who)
        .query(
            "(plan (sort (project (get changes :as c) c.id) (asc id)))",
            Vec::new(),
        )
        .await
        .unwrap();
    rows.rows().iter().map(|r| format!("{:?}", r[0])).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert reads compare two date columns, and a date column with a date
/// literal, and inserts must make two dates equal.
async fn policies_compare_dates() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut root) = database(dir.path()).await;
    baseline(
        &mut root,
        r#"permit (principal is Admin, action, resource);
permit (principal, action == Action::"read", resource is User);
permit (principal, action in [Action::"read", Action::"insert"], resource is Change) when { principal == resource.owner };
forbid (principal, action == Action::"read", resource is Change) when { resource.approved < resource.effective };
forbid (principal, action == Action::"read", resource is Change) when { resource.effective <= datetime("2026-12-31") };
forbid (principal, action == Action::"insert", resource is Change) unless { resource.approved == resource.effective };"#,
    )
    .await
    .expect("policies over dates validate and activate");

    // Row 2 was approved before it took effect; row 3 is too early.
    assert_eq!(ids(&engine, user(1)).await, ["Int8(1)"]);
    assert!(ids(&engine, user(2)).await.is_empty());

    let mut ann = session(&engine, user(1));
    let insert = |id: i64, effective: &str, approved: &str| {
        format!(
            r#"(plan (insert changes (values (columns a b c d) (row {id} 1 (date "{effective}") (date "{approved}"))) (columns id owner effective approved)))"#
        )
    };
    let refused = ann
        .query(&insert(4, "2027-02-01", "2027-02-02"), Vec::new())
        .await
        .expect_err("dates that differ are refused");
    assert_eq!(refused.sqlstate(), "42501", "{refused}");
    ann.query(&insert(5, "2027-02-01", "2027-02-01"), Vec::new())
        .await
        .expect("equal dates are allowed");
    assert_eq!(ids(&engine, user(1)).await, ["Int8(1)", "Int8(5)"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a datetime with a time of day, which no date column equals,
/// fails closed rather than being read as a date.
async fn times_of_day_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut root) = database(dir.path()).await;
    baseline(
        &mut root,
        r#"permit (principal is Admin, action, resource);
permit (principal, action == Action::"read", resource is User);
permit (principal, action == Action::"read", resource is Change) when { resource.effective > datetime("2026-01-01T12:00:00Z") };"#,
    )
    .await
    .expect("the policy validates");
    let read = session(&engine, user(1))
        .query("(plan (get changes))", Vec::new())
        .await;
    assert!(
        read.is_err(),
        "a time of day isn't lowered as a date: {read:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a principal's date attribute reaches read conditions, an
/// insert's date can be required to equal one on the row it references (as
/// an approval repeats its proposal), and inserts compare dates' order.
async fn principals_and_references_carry_dates() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, mut root) = database(dir.path()).await;
    baseline(
        &mut root,
        r#"permit (principal is Admin, action, resource);
permit (principal, action == Action::"read", resource is User);
permit (principal, action == Action::"read", resource is Change) when { principal == resource.owner && resource.effective >= principal.hired };
permit (principal, action == Action::"insert", resource is Record) when { resource.effective >= datetime("2027-01-01") };
forbid (principal, action == Action::"insert", resource is Record) unless { resource.effective == resource.change.effective };"#,
    )
    .await
    .expect("policies over dates validate and activate");

    // User 1 was hired on 2027-02-01: only change 2 takes effect after.
    assert_eq!(ids(&engine, user(1)).await, ["Int8(2)"]);

    let mut ann = session(&engine, user(1));
    let record = |id: i64, change: i64, effective: &str| {
        format!(
            r#"(plan (insert records (values (columns a b c) (row {id} {change} (date "{effective}"))) (columns id change effective)))"#
        )
    };
    let refused = ann
        .query(&record(1, 1, "2027-01-02"), Vec::new())
        .await
        .expect_err("a record repeats its change's date");
    assert_eq!(refused.sqlstate(), "42501", "{refused}");
    ann.query(&record(2, 1, "2027-01-01"), Vec::new())
        .await
        .expect("the same date is allowed");
    let early = ann
        .query(&record(3, 3, "2026-12-31"), Vec::new())
        .await
        .expect_err("and inserts compare dates' order");
    assert_eq!(early.sqlstate(), "42501", "{early}");
}
