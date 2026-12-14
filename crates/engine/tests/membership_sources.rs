//! Memberships from several namespaces (ADR-0046 phase 3): `portal` and
//! `hr` each declare `User in crm.Contact`, with their own edges. A user is
//! in a contact through either, each source is dropped on its own, and
//! every source's closure table holds the same closure.

mod support;

use interlaken_engine::catalog::{EntitySpec, MembershipSpec};
use interlaken_engine::policy::{PolicyDocument, PolicyLanguage};
use interlaken_engine::{Engine, Session};
use interlaken_ir::security::EntityUid;
use support::session::{admin, create, session, table};

/// Return user `n`.
fn user(n: i64) -> EntityUid {
    EntityUid::long("User", n)
}

/// Propose, verify and activate Cedar `body` as `scope`'s set (`""` for
/// the baseline) as admin.
async fn policies(root: &mut Session, scope: &str, body: &str) {
    let document = PolicyDocument {
        language: PolicyLanguage::Cedar,
        body: body.into(),
    };
    let id = if scope.is_empty() {
        root.submit_policies(&document, "").await.unwrap()
    } else {
        root.submit_scoped_policies(scope, &document, "").await.unwrap()
    };
    root.verify_policies(id).await.unwrap();
    root.activate_policies(id, true).await.unwrap();
}

/// Users 1 to 4, and contacts 1 to 4 in `crm` (owned by user 4), readable
/// by the users in them; namespaces `portal` (owned by user 1) and `hr`
/// (owned by user 2), each with an edges table `links` and a closure table
/// `link_closure`.
async fn database(dir: &std::path::Path) -> Engine {
    let engine = create(dir).await;
    let mut root = session(&engine, admin());
    root.create_namespace("crm", &user(4)).await.unwrap();
    root.create_namespace("portal", &user(1)).await.unwrap();
    root.create_namespace("hr", &user(2)).await.unwrap();
    root.create_table(&table("users", &[("id", "int8")], &["id"])).await.unwrap();
    root.create_table(&table("crm.contacts", &[("id", "int8")], &["id"])).await.unwrap();
    for namespace in ["portal", "hr"] {
        root.create_table(&table(&format!("{namespace}.links"), &[("member", "int8"), ("contact", "int8")], &["member", "contact"]))
            .await
            .unwrap();
        root.create_table(&table(
            &format!("{namespace}.link_closure"),
            &[("descendant", "int8"), ("ancestor", "int8"), ("paths", "int8")],
            &["descendant", "ancestor"],
        ))
        .await
        .unwrap();
    }
    for statement in [
        "(plan (insert users (values (columns a) (row 1) (row 2) (row 3) (row 4)) (columns id)))",
        "(plan (insert crm.contacts (values (columns a) (row 1) (row 2) (row 3) (row 4)) (columns id)))",
    ] {
        root.query(statement, Vec::new()).await.unwrap();
    }
    for (name, table) in [("User", "users"), ("crm.Contact", "crm.contacts")] {
        root.declare_entity(&EntitySpec {
            name: name.into(),
            table: table.into(),
            key: "id".into(),
            attributes: Vec::new(),
        })
        .await
        .unwrap();
    }
    policies(&mut root, "", "permit (principal is Admin, action, resource);").await;
    policies(&mut root, "crm", r#"permit (principal, action == Action::"read", resource is crm::Contact) when { principal in resource };"#).await;
    engine
}

/// Return `namespace`'s source of `User in crm.Contact`.
fn source(namespace: &str) -> MembershipSpec {
    MembershipSpec {
        member: "User".into(),
        group: "crm.Contact".into(),
        edges: format!("{namespace}.links"),
        edge_columns: ("member".into(), "contact".into()),
        closure: format!("{namespace}.link_closure"),
        closure_columns: ("descendant".into(), "ancestor".into(), "paths".into()),
    }
}

/// Add edges `(member, contact)` to `namespace`'s links, as admin.
async fn link(engine: &Engine, namespace: &str, edges: &[(i64, i64)]) {
    let rows: Vec<String> = edges.iter().map(|(m, c)| format!("(row {m} {c})")).collect();
    session(engine, admin())
        .query(&format!("(plan (insert {namespace}.links (values (columns a b) {}) (columns member contact)))", rows.join(" ")), Vec::new())
        .await
        .unwrap();
}

/// Return the contacts user `n` reads.
async fn contacts(engine: &Engine, n: i64) -> Vec<i64> {
    let rows = session(engine, user(n))
        .query("(plan (get crm.contacts))", Vec::new())
        .await
        .unwrap();
    let mut ids: Vec<i64> = rows.rows().iter().map(|r| match r[0] {
        interlaken_ir::interp::Datum::Int8(v) => v,
        ref other => panic!("{other:?}"),
    }).collect();
    ids.sort_unstable();
    ids
}

/// Return `namespace`'s closure rows, as admin.
async fn closure(engine: &Engine, namespace: &str) -> Vec<String> {
    let rows = session(engine, admin())
        .query(&format!("(plan (get {namespace}.link_closure))"), Vec::new())
        .await
        .unwrap();
    let mut out: Vec<String> = rows.rows().iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert two namespaces' sources of one membership combine: a user is in
/// a contact through either's edges, existing edges count when a source is
/// declared, both closure tables stay alike, and dropping one source
/// leaves the other's edges in force.
async fn sources_combine_and_drop_independently() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    root.declare_membership(&source("portal")).await.unwrap();
    link(&engine, "portal", &[(1, 1)]).await;
    // hr's edges exist before its source: they count when it's declared.
    link(&engine, "hr", &[(1, 1), (2, 2)]).await;
    root.declare_membership(&source("hr")).await.unwrap();
    assert_eq!(contacts(&engine, 1).await, [1]);
    assert_eq!(contacts(&engine, 2).await, [2]);
    // Edges written after, through either source, reach both closures.
    link(&engine, "hr", &[(3, 3)]).await;
    assert_eq!(contacts(&engine, 3).await, [3]);
    assert_eq!(closure(&engine, "portal").await, closure(&engine, "hr").await);
    assert_eq!(closure(&engine, "portal").await.len(), 3, "user 1 in contact 1 through two paths is one pair");

    // One source per namespace.
    root.create_table(&table("hr.more", &[("member", "int8"), ("contact", "int8")], &["member", "contact"])).await.unwrap();
    root.create_table(&table("hr.more_closure", &[("descendant", "int8"), ("ancestor", "int8"), ("paths", "int8")], &["descendant", "ancestor"]))
        .await
        .unwrap();
    let again = MembershipSpec {
        edges: "hr.more".into(),
        closure: "hr.more_closure".into(),
        ..source("hr")
    };
    let error = root.declare_membership(&again).await.unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error}");

    // hr's owner drops hr's source: its edges stop counting, portal's stay.
    session(&engine, user(2)).drop_membership("User", "crm.Contact").await.unwrap();
    assert_eq!(contacts(&engine, 1).await, [1], "portal's edge");
    assert!(contacts(&engine, 2).await.is_empty());
    assert!(contacts(&engine, 3).await.is_empty());
    // portal's owner may not drop it as hr's, and drops portal's.
    let mut hr_owner = session(&engine, user(2));
    let error = hr_owner.drop_membership("User", "crm.Contact").await.unwrap_err();
    assert_eq!(error.sqlstate(), "42501", "{error}");
    session(&engine, user(1)).drop_membership("User", "crm.Contact").await.unwrap();
    assert!(contacts(&engine, 1).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert the first source's drop leaves the next one's closure to be
/// read, and dropping a source's namespace takes its edges away too.
async fn the_first_source_can_go() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    root.declare_membership(&source("portal")).await.unwrap();
    root.declare_membership(&source("hr")).await.unwrap();
    link(&engine, "portal", &[(1, 1)]).await;
    link(&engine, "hr", &[(2, 2)]).await;

    // Several sources: the search path says whose to drop.
    let error = root.drop_membership("User", "crm.Contact").await.unwrap_err();
    assert!(error.to_string().contains("search path"), "{error}");
    root.set_search_path(["portal", "public"]);
    root.drop_membership("User", "crm.Contact").await.unwrap();
    assert!(contacts(&engine, 1).await.is_empty(), "portal's edge is gone");
    assert_eq!(contacts(&engine, 2).await, [2], "hr's closure is read now");
    link(&engine, "hr", &[(4, 4)]).await;
    assert_eq!(contacts(&engine, 4).await, [4]);

    // portal declares it again; then hr's namespace goes.
    root.set_search_path(["public"]);
    // Only the engine writes closure tables.
    session(&engine, admin()).query("(plan (delete portal.link_closure))", Vec::new()).await.unwrap_err();
    let mut fresh = session(&engine, admin());
    fresh.create_table(&table("portal.links2", &[("member", "int8"), ("contact", "int8")], &["member", "contact"])).await.unwrap();
    fresh
        .create_table(&table("portal.closure2", &[("descendant", "int8"), ("ancestor", "int8"), ("paths", "int8")], &["descendant", "ancestor"]))
        .await
        .unwrap();
    fresh
        .declare_membership(&MembershipSpec {
            edges: "portal.links2".into(),
            closure: "portal.closure2".into(),
            ..source("portal")
        })
        .await
        .unwrap();
    assert_eq!(contacts(&engine, 2).await, [2], "the new source's closure starts as a copy");
    fresh.drop_namespace("hr", true).await.unwrap();
    assert!(contacts(&engine, 2).await.is_empty(), "hr's edges went with it");
    assert!(contacts(&engine, 4).await.is_empty());
    let rows = session(&engine, admin()).query("(plan (get portal.closure2))", Vec::new()).await.unwrap();
    assert_eq!(rows.row_count(), 0, "portal's closure holds nothing of hr's");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert dropping a membership's only source takes its paths away, and
/// declaring it again over the same edges counts them.
async fn a_source_declared_again_counts_its_edges() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    root.declare_membership(&source("portal")).await.unwrap();
    link(&engine, "portal", &[(1, 1), (2, 1)]).await;
    assert_eq!(contacts(&engine, 2).await, [1]);
    root.drop_membership("User", "crm.Contact").await.unwrap();
    assert!(closure(&engine, "portal").await.is_empty(), "its paths are gone");
    root.declare_membership(&source("portal")).await.unwrap();
    assert_eq!(contacts(&engine, 1).await, [1]);
    assert_eq!(contacts(&engine, 2).await, [1]);
    assert_eq!(closure(&engine, "portal").await.len(), 2);
}
