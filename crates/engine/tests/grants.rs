//! Policy-governed grants (ADR-0046 phases 1 and 2): changes concerning
//! another namespace's types need the right to grant on them, and policies
//! granted from one namespace's set decide requests on another's types.

mod support;

use interlaken_engine::catalog::{AttributeSpec, EntitySpec, ForeignKeySpec, IndexKey, IndexSpec, MembershipSpec};
use interlaken_engine::policy::{PolicyDocument, PolicyLanguage};
use interlaken_engine::{Engine, EngineError, Session};
use interlaken_ir::security::EntityUid;
use support::session::{admin, create, session, table};

/// Return user `n`.
fn user(n: i64) -> EntityUid {
    EntityUid::long("User", n)
}

/// Return Cedar policies as a document.
fn cedar(body: &str) -> PolicyDocument {
    PolicyDocument {
        language: PolicyLanguage::Cedar,
        body: body.into(),
    }
}

/// Propose, verify and activate `body` as `scope`'s set as `who`.
async fn scoped(who: &mut Session, scope: &str, body: &str) -> Result<i64, EngineError> {
    let id = who.submit_scoped_policies(scope, &cedar(body), "").await?;
    who.verify_policies(id).await?;
    who.activate_policies(id, true).await
}

/// Assert `result` was refused with SQLSTATE `42501`.
fn refused<T: std::fmt::Debug>(result: Result<T, EngineError>) {
    let error = result.unwrap_err();
    assert_eq!(error.sqlstate(), "42501", "{error}");
}

/// app's set letting everyone read crm's contacts.
const READ_CONTACTS: &str =
    r#"permit (principal, action == Action::"read", resource is crm::Contact);"#;

/// crm's grant policies: user 1 may grant `permit`s of reading contacts,
/// and nothing that names `delete`.
const CRM_GRANTS: &str = r#"permit (principal == User::"1", action == Action::"grant", resource == Type::"crm::Contact")
  when { context.kind == "permit" };
forbid (principal, action == Action::"grant", resource == Type::"crm::Contact")
  when { context.actions.contains(Action::"delete") };"#;

/// Users 1 to 3 in `public`; namespace `app` (owned by user 1) with
/// `app.Todo` over `app.todos`, and `crm` (owned by user 2) with
/// `crm.Contact` over `crm.contacts`; every user owns one of each.
async fn database(dir: &std::path::Path) -> Engine {
    let engine = create(dir).await;
    let mut root = session(&engine, admin());
    root.create_namespace("app", &user(1)).await.unwrap();
    root.create_namespace("crm", &user(2)).await.unwrap();
    root.create_table(&table("users", &[("id", "int8")], &["id"]))
        .await
        .unwrap();
    let owned = |name: &str| table(name, &[("id", "int8"), ("owner", "int8")], &["id"]);
    root.create_table(&owned("app.todos")).await.unwrap();
    root.create_table(&owned("crm.contacts")).await.unwrap();
    for statement in [
        "(plan (insert users (values (columns a) (row 1) (row 2) (row 3)) (columns id)))",
        "(plan (insert app.todos (values (columns a b) (row 1 1) (row 2 2) (row 3 3)) (columns id owner)))",
        "(plan (insert crm.contacts (values (columns a b) (row 1 1) (row 2 2) (row 3 3)) (columns id owner)))",
    ] {
        root.query(statement, Vec::new()).await.unwrap();
    }
    root.declare_entity(&EntitySpec {
        name: "User".into(),
        table: "users".into(),
        key: "id".into(),
        attributes: Vec::new(),
    })
    .await
    .unwrap();
    for (name, table) in [("Todo", "app.todos"), ("Contact", "crm.contacts")] {
        root.declare_entity(&EntitySpec {
            name: name.into(),
            table: table.into(),
            key: "id".into(),
            attributes: vec![AttributeSpec::reference("owner", "owner", "User")],
        })
        .await
        .unwrap();
    }
    let id = root
        .submit_policies(
            &cedar(
                r#"permit (principal is Admin, action, resource);
permit (principal, action == Action::"read", resource is User);
forbid (principal == User::"3", action, resource);"#,
            ),
            "",
        )
        .await
        .unwrap();
    root.verify_policies(id).await.unwrap();
    root.activate_policies(id, true).await.unwrap();
    engine
}

/// Return how many rows of `table` `who` reads.
async fn count(engine: &Engine, who: EntityUid, table: &str) -> usize {
    session(engine, who)
        .query(&format!("(plan (get {table}))"), Vec::new())
        .await
        .unwrap()
        .row_count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a permit on another namespace's type needs the right to grant
/// it, which that namespace's grant policies give, for exactly the kinds
/// and actions they allow; the grant is recorded, and decides requests.
async fn permits_need_the_right_to_grant() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut app = session(&engine, user(1));
    refused(scoped(&mut app, "app", READ_CONTACTS).await);
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 0, "nothing applied");

    let mut crm = session(&engine, user(2));
    scoped(&mut crm, "grants:crm", CRM_GRANTS).await.unwrap();
    scoped(&mut app, "app", READ_CONTACTS).await.unwrap();
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 3);
    assert_eq!(count(&engine, user(2), "crm.contacts").await, 3);
    assert_eq!(count(&engine, user(3), "crm.contacts").await, 0, "the baseline's forbid binds");
    assert_eq!(count(&engine, user(1), "app.todos").await, 0, "nothing granted on app's own type");

    let grants = session(&engine, admin()).recorded_grants().await.unwrap();
    assert_eq!(grants.len(), 1);
    assert_eq!(
        (grants[0].scope.as_str(), grants[0].ty.as_str(), grants[0].kind.as_str(), grants[0].actions.as_str()),
        ("app", "crm.Contact", "permit", "read")
    );
    assert_eq!(grants[0].principal, user(1).to_string());

    // The forbid binds: no granting delete; and a condition isn't a permit.
    refused(
        scoped(
            &mut app,
            "app",
            r#"permit (principal, action in [Action::"read", Action::"delete"], resource is crm::Contact);"#,
        )
        .await,
    );
    refused(
        scoped(
            &mut app,
            "app",
            r#"permit (principal, action == Action::"read", resource is app::Todo) when { principal in crm::Contact::"1" };"#,
        )
        .await,
    );
    // Removing app's set removes its effect.
    scoped(&mut app, "app", "").await.unwrap();
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a forbid in the owner's set overrides a permit granted from
/// another set, and the owner's own permits still apply beside it.
async fn the_owners_forbids_bind() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut crm = session(&engine, user(2));
    scoped(&mut crm, "grants:crm", CRM_GRANTS).await.unwrap();
    scoped(&mut session(&engine, user(1)), "app", READ_CONTACTS).await.unwrap();
    scoped(
        &mut crm,
        "crm",
        r#"forbid (principal, action, resource is crm::Contact) when { resource.owner == User::"2" };"#,
    )
    .await
    .unwrap();
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert activating a set with policies on another namespace's types
/// supersedes that namespace's pending proposals, verified against what
/// was there before.
async fn granting_supersedes_the_owners_proposals() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut crm = session(&engine, user(2));
    scoped(&mut crm, "grants:crm", CRM_GRANTS).await.unwrap();
    let pending = crm
        .submit_scoped_policies("crm", &cedar(r#"permit (principal, action == Action::"read", resource is crm::Contact);"#), "")
        .await
        .unwrap();
    crm.verify_policies(pending).await.unwrap();
    scoped(&mut session(&engine, user(1)), "app", READ_CONTACTS).await.unwrap();
    let error = crm.activate_policies(pending, true).await.unwrap_err();
    assert!(matches!(error, EngineError::NotPending(_)), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert `admin` may grant anything, and a namespace's owner on its own
/// types without grant policies.
async fn admin_and_owners_may_grant() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    scoped(&mut root, "app", READ_CONTACTS).await.unwrap();
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 3);
    let grants = root.recorded_grants().await.unwrap();
    assert_eq!(grants[0].principal, admin().to_string());

    // Owning crm doesn't let its owner change app's set.
    refused(scoped(&mut session(&engine, user(2)), "app", READ_CONTACTS).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert who changes grant policies: a namespace's owner its own, naming
/// only its types; `admin` the database-wide set, which grants on any type.
async fn grant_policies_belong_to_their_owners() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    refused(scoped(&mut session(&engine, user(1)), "grants:crm", CRM_GRANTS).await);
    refused(
        scoped(
            &mut session(&engine, user(2)),
            "grants:crm",
            r#"permit (principal, action == Action::"grant", resource == Type::"app::Todo");"#,
        )
        .await,
    );
    refused(scoped(&mut session(&engine, user(2)), "grants", CRM_GRANTS).await);

    let mut root = session(&engine, admin());
    scoped(
        &mut root,
        "grants",
        r#"permit (principal == User::"1", action == Action::"grant", resource == Type::"crm::Contact");"#,
    )
    .await
    .unwrap();
    scoped(&mut session(&engine, user(1)), "app", READ_CONTACTS).await.unwrap();
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert memberships into, foreign keys to and attributes referencing
/// another namespace's types are grants: `membership` and `condition`.
async fn references_are_grants() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut app = session(&engine, user(1));
    app.create_table(&table(
        "app.links",
        &[("id", "int8"), ("member", "int8"), ("contact", "int8")],
        &["id"],
    ))
    .await
    .unwrap();
    app.create_index(&IndexSpec {
        name: "links_contact".into(),
        table: "app.links".into(),
        columns: vec![IndexKey::asc("contact")],
        unique: false,
        nones_distinct: true,
    })
    .await
    .unwrap();
    app.create_table(&table(
        "app.link_closure",
        &[("descendant", "int8"), ("ancestor", "int8"), ("paths", "int8")],
        &["descendant", "ancestor"],
    ))
    .await
    .unwrap();
    let membership = MembershipSpec {
        member: "User".into(),
        group: "crm.Contact".into(),
        edges: "app.links".into(),
        edge_columns: ("member".into(), "contact".into()),
        closure: "app.link_closure".into(),
        closure_columns: ("descendant".into(), "ancestor".into(), "paths".into()),
    };
    let fk = ForeignKeySpec::new("links_contact", "app.links", ["contact"], "crm.contacts", ["id"]);
    let link = EntitySpec {
        name: "Link".into(),
        table: "app.links".into(),
        key: "id".into(),
        attributes: vec![AttributeSpec::reference("contact", "contact", "crm.Contact")],
    };
    refused(app.declare_membership(&membership).await);
    refused(app.create_foreign_key(&fk).await);
    refused(app.declare_entity(&link).await);

    scoped(
        &mut session(&engine, user(2)),
        "grants:crm",
        r#"permit (principal == User::"1", action == Action::"grant", resource == Type::"crm::Contact")
  when { ["membership", "condition"].contains(context.kind) };"#,
    )
    .await
    .unwrap();
    app.declare_membership(&membership).await.unwrap();
    app.create_foreign_key(&fk).await.unwrap();
    app.declare_entity(&link).await.unwrap();
    let mut kinds: Vec<String> = app
        .recorded_grants()
        .await
        .unwrap()
        .into_iter()
        .map(|g| format!("{} {}", g.ty, g.kind))
        .collect();
    kinds.sort();
    assert_eq!(kinds, ["crm.Contact condition", "crm.Contact membership"]);

    // The membership is app's: its owner drops it, crm's can't.
    refused(session(&engine, user(2)).drop_membership("User", "crm.Contact").await);
    app.drop_membership("User", "crm.Contact").await.unwrap();

    // Declared again, it goes when app's namespace is dropped.
    app.declare_membership(&membership).await.unwrap();
    let mut root = session(&engine, admin());
    root.drop_namespace("app", true).await.unwrap();
    root.drop_namespace("crm", true).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert an `admin` session granting as another principal is held to that
/// principal's right to grant, and records the grant as theirs; only an
/// `admin` session may grant as someone else.
async fn admin_grants_as_its_grantor() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    root.set_grantor(Some(user(1)));
    refused(scoped(&mut root, "app", READ_CONTACTS).await);
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 0, "nothing applied");

    scoped(&mut session(&engine, user(2)), "grants:crm", CRM_GRANTS).await.unwrap();
    scoped(&mut root, "app", READ_CONTACTS).await.unwrap();
    assert_eq!(count(&engine, user(1), "crm.contacts").await, 3);
    let grants = root.recorded_grants().await.unwrap();
    assert_eq!(grants[0].principal, user(1).to_string(), "the grant is the grantor's");

    // A grantor who may not grant gets nothing through admin's session.
    root.set_grantor(Some(user(3)));
    refused(scoped(&mut root, "app", r#"permit (principal, action == Action::"update", resource is crm::Contact);"#).await);

    // Only admin grants as someone else.
    let mut app = session(&engine, user(1));
    app.set_grantor(Some(user(2)));
    refused(scoped(&mut app, "app", READ_CONTACTS).await);
}
