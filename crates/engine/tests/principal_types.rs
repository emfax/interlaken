//! Principal types with no table (ADR-0042 phase 1, backlog
//! `undeclared-principal-types`), and entity types marked as able to act
//! (ADR-0047).

mod support;

use interlaken_engine::catalog::{AttributeSpec, EntitySpec};
use interlaken_engine::policy::{PolicyDocument, PolicyLanguage};
use interlaken_engine::{Engine, Session};
use interlaken_ir::security::EntityUid;
use support::session::{admin, create, session, table};

/// Activate Cedar `policies` as `root`.
async fn activate_cedar(root: &mut Session, policies: &str) {
    let document = PolicyDocument {
        language: PolicyLanguage::Cedar,
        body: policies.into(),
    };
    let id = root.submit_policies(&document, "").await.unwrap();
    root.verify_policies(id).await.unwrap();
    root.activate_policies(id, true).await.unwrap();
}

/// Create a governed `docs` table, with the `User` type declared too.
async fn database(dir: &std::path::Path) -> Engine {
    let engine = create(dir).await;
    let mut root = session(&engine, admin());
    root.create_table(&table("users", &[("id", "int8")], &["id"]))
        .await
        .unwrap();
    root.create_table(&table(
        "docs",
        &[("id", "int8"), ("owner", "int8")],
        &["id"],
    ))
    .await
    .unwrap();
    root.declare_entity(&EntitySpec {
        name: "User".into(),
        table: "users".into(),
        key: "id".into(),
        attributes: Vec::new(),
    })
    .await
    .unwrap();
    root.declare_entity(&EntitySpec {
        name: "Doc".into(),
        table: "docs".into(),
        key: "id".into(),
        attributes: vec![AttributeSpec::reference("owner", "owner", "User")],
    })
    .await
    .unwrap();
    engine
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert Cedar policies can name the first administrator's type, declared
/// at creation, and declared service types; undeclared types are denied,
/// not invalid.
async fn principal_types_without_tables() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    activate_cedar(
        &mut root,
        r#"permit (principal is Admin, action, resource);
permit (principal is User, action == Action::"read", resource is Doc) when { resource.owner == principal };"#,
    )
    .await;
    root.query(
        "(plan (insert docs (values (columns a b) (row 1 1) (row 2 2)) (columns id owner)))",
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(
        root.query("(plan (get docs))", Vec::new())
            .await
            .unwrap()
            .row_count(),
        2
    );

    // An undeclared type sees nothing, without an error.
    let mut service = session(&engine, EntityUid::str("Service", "indexer"));
    assert_eq!(
        service
            .query("(plan (get docs))", Vec::new())
            .await
            .unwrap()
            .row_count(),
        0
    );

    // Declared, and granted by a policy, it reads everything.
    root.declare_principal_type("Service").await.unwrap();
    activate_cedar(
        &mut root,
        r#"permit (principal is Admin, action, resource);
permit (principal is Service, action == Action::"read", resource);"#,
    )
    .await;
    assert_eq!(
        service
            .query("(plan (get docs))", Vec::new())
            .await
            .unwrap()
            .row_count(),
        2
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert redeclaring a principal type changes nothing, and an entity type
/// replaces a principal type of the same name. (Declaring an entity type's
/// name marks it as able to act: see `entity_types_that_may_act`.)
async fn names_are_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    // Declared at creation; declaring it again changes nothing.
    root.declare_principal_type("Admin").await.unwrap();
    root.create_table(&table("admins", &[("id", "text")], &["id"]))
        .await
        .unwrap();
    let admins = EntitySpec {
        name: "Admin".into(),
        table: "admins".into(),
        key: "id".into(),
        attributes: Vec::new(),
    };
    root.declare_entity(&admins).await.unwrap();
    assert_eq!(
        root.drop_principal_type("Admin")
            .await
            .unwrap_err()
            .sqlstate(),
        "42P16"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert Cedar policies activate on a database with no entity types yet,
/// whose generated schema has no resource types.
async fn cedar_activates_without_entity_types() {
    let dir = tempfile::tempdir().unwrap();
    let engine = support::session::create(dir.path()).await;
    let mut root = session(&engine, admin());
    let id = root
        .submit_policies(
            &interlaken_engine::policy::PolicyDocument {
                language: interlaken_engine::policy::PolicyLanguage::Cedar,
                body: "permit (principal is Admin, action, resource);".into(),
            },
            "",
        )
        .await
        .unwrap();
    root.verify_policies(id).await.unwrap();
    root.activate_policies(id, true).await.unwrap();
}

/// Return how many docs `who` reads.
async fn docs(engine: &Engine, who: EntityUid) -> usize {
    session(engine, who)
        .query("(plan (get docs))", Vec::new())
        .await
        .unwrap()
        .row_count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert that once an entity type is marked as able to act, only marked
/// entity types and principal types with no table are principals: others
/// are denied, even by a policy written for them, which no longer applies.
/// The mark is dumped after the entity type, and dropping it restores the
/// rule that every entity type may act.
async fn entity_types_that_may_act() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut root = session(&engine, admin());
    let own = r#"permit (principal is User, action == Action::"read", resource is Doc) when { resource.owner == principal };"#;
    let itself = r#"permit (principal is Doc, action == Action::"read", resource is Doc) when { principal == resource };"#;
    activate_cedar(&mut root, &format!("permit (principal is Admin, action, resource);\n{own}\n{itself}")).await;
    root.query(
        "(plan (insert docs (values (columns a b) (row 1 1) (row 2 2)) (columns id owner)))",
        Vec::new(),
    )
    .await
    .unwrap();
    // With no entity type marked, any may act.
    assert_eq!(docs(&engine, EntityUid::long("Doc", 1)).await, 1);
    assert_eq!(docs(&engine, EntityUid::long("User", 1)).await, 1);

    root.declare_principal_type("User").await.unwrap();
    assert_eq!(docs(&engine, EntityUid::long("User", 1)).await, 1);
    assert_eq!(docs(&engine, EntityUid::long("Doc", 1)).await, 0, "a Doc can't act");
    assert_eq!(docs(&engine, admin()).await, 2, "principal types with no table still act");
    // The policy for docs acting still activates, and still doesn't apply.
    activate_cedar(&mut root, &format!("permit (principal is Admin, action, resource);\n{own}\n{itself}")).await;
    assert_eq!(docs(&engine, EntityUid::long("Doc", 1)).await, 0);

    // The mark is dumped after the entity type it marks.
    let text = root.schema_text().await.unwrap();
    let entity = text.find("(declare-entity User").expect(&text);
    let mark = text.find("(declare-principal-type User)").expect(&text);
    assert!(entity < mark, "{text}");

    // Dropping the mark lets every entity type act again.
    root.drop_principal_type("User").await.unwrap();
    assert_eq!(docs(&engine, EntityUid::long("Doc", 1)).await, 1);
}
