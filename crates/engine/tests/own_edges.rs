//! Write checks on rows that are their own group's edges (ADR-0018).
//!
//! A note names its team (`Team in Note` over `notes (team id)`), so the
//! team's members reach the note through the note's own row. Inserting a
//! note, or moving one to another team, changes that edge, and the write
//! check sees it: members may add notes to their team and may not move one
//! to a team they're not in. Edges a row adds between other entities (a
//! user in a team) never authorize the row itself.

mod support;

use interlaken_engine::catalog::{AttributeSpec, EntitySpec, MembershipSpec};
use interlaken_engine::policy::{PolicyDocument, PolicyLanguage};
use interlaken_engine::{Engine, EngineError, Session};
use interlaken_ir::interp::Datum;
use interlaken_ir::security::EntityUid;
use support::session::{admin, create, session, table};

/// The policies: members of a note's team use the note, and members of a
/// team manage its memberships.
const POLICIES: &str = r#"permit (principal is Admin, action, resource);
permit (principal is User, action, resource is Note) when { principal in resource };
permit (principal is User, action, resource is TeamMember) when { principal in resource.team };"#;

/// Create the teams and notes fixture with `POLICIES` active: user 1 in
/// team 10, user 2 in team 20, and note 100 in team 10.
async fn database(dir: &std::path::Path) -> Engine {
    let engine = create(dir).await;
    let mut root = session(&engine, admin());
    for spec in [
        table("users", &[("id", "int8")], &["id"]),
        table("teams", &[("id", "int8")], &["id"]),
        table(
            "team_members",
            &[("id", "int8"), ("member", "int8"), ("team", "int8")],
            &["id"],
        ),
        table(
            "notes",
            &[("id", "int8"), ("team", "int8"), ("body", "text")],
            &["id"],
        ),
        table(
            "user_note_edges",
            &[("member", "int8"), ("grp", "int8")],
            &["member", "grp"],
        ),
    ] {
        root.create_table(&spec).await.unwrap();
    }
    for name in [
        "user_team_closure",
        "team_note_closure",
        "user_note_closure",
    ] {
        root.create_table(&table(
            name,
            &[
                ("descendant", "int8"),
                ("ancestor", "int8"),
                ("paths", "int8"),
            ],
            &["descendant", "ancestor"],
        ))
        .await
        .unwrap();
    }
    for (name, table, attributes) in [
        ("User", "users", Vec::new()),
        ("Team", "teams", Vec::new()),
        (
            "TeamMember",
            "team_members",
            vec![AttributeSpec::reference("team", "team", "Team")],
        ),
        ("Note", "notes", Vec::new()),
    ] {
        root.declare_entity(&EntitySpec {
            name: name.into(),
            table: table.into(),
            key: "id".into(),
            attributes,
        })
        .await
        .unwrap();
    }
    for (member, group, edges, edge_columns, closure) in [
        (
            "User",
            "Team",
            "team_members",
            ("member", "team"),
            "user_team_closure",
        ),
        ("Team", "Note", "notes", ("team", "id"), "team_note_closure"),
        (
            "User",
            "Note",
            "user_note_edges",
            ("member", "grp"),
            "user_note_closure",
        ),
    ] {
        root.declare_membership(&MembershipSpec {
            member: member.into(),
            group: group.into(),
            edges: edges.into(),
            edge_columns: (edge_columns.0.into(), edge_columns.1.into()),
            closure: closure.into(),
            closure_columns: ("descendant".into(), "ancestor".into(), "paths".into()),
        })
        .await
        .unwrap();
    }
    let document = PolicyDocument {
        language: PolicyLanguage::Cedar,
        body: POLICIES.into(),
    };
    let id = root.submit_policies(&document, "").await.unwrap();
    root.verify_policies(id).await.unwrap();
    root.activate_policies(id, true).await.unwrap();
    for q in [
        "(plan (insert users (values (columns i) (row 1) (row 2)) (columns id)))",
        "(plan (insert teams (values (columns i) (row 10) (row 20)) (columns id)))",
        "(plan (insert team_members (values (columns i m t) (row 1 1 10) (row 2 2 20)) (columns id member team)))",
        "(plan (insert notes (values (columns i t b) (row 100 10 \"a\")) (columns id team body)))",
    ] {
        root.query(q, Vec::new()).await.unwrap();
    }
    engine
}

/// Return a session for user `id`.
fn user(engine: &Engine, id: i64) -> Session {
    session(engine, EntityUid::long("User", id))
}

/// Return the SQLSTATE of a failed statement.
fn state<T: std::fmt::Debug>(r: Result<T, EngineError>) -> &'static str {
    r.unwrap_err().sqlstate()
}

/// Return the ids and teams of the notes, as the administrator sees them.
async fn notes(engine: &Engine) -> Vec<(i64, i64)> {
    let mut root = session(engine, admin());
    let mut out: Vec<(i64, i64)> = root
        .query("(plan (get notes))", Vec::new())
        .await
        .unwrap()
        .rows()
        .iter()
        .map(|r| match (&r[0], &r[1]) {
            (Datum::Int8(id), Datum::Int8(team)) => (*id, *team),
            other => panic!("unexpected note {other:?}"),
        })
        .collect();
    out.sort_unstable();
    out
}

/// Insert note `id` into `team` as `s`.
async fn add_note(s: &mut Session, id: i64, team: i64) -> Result<(), EngineError> {
    s.query(
        &format!(
            "(plan (insert notes (values (columns i t b) (row {id} {team} \"n\")) (columns id team body)))"
        ),
        Vec::new(),
    )
    .await
    .map(drop)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a member may add a note to their team, which they then read,
/// and not to another team, even alongside one of their own.
async fn inserts_follow_the_rows_own_edge() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut one = user(&engine, 1);
    add_note(&mut one, 101, 10).await.unwrap();
    assert_eq!(state(add_note(&mut one, 102, 20).await), "42501");
    let both = one
        .query(
            "(plan (insert notes (values (columns i t b) (row 103 10 \"n\") (row 104 20 \"n\")) (columns id team body)))",
            Vec::new(),
        )
        .await;
    assert_eq!(state(both), "42501");
    assert_eq!(notes(&engine).await, [(100, 10), (101, 10)]);
    let read = one
        .query("(plan (filter (get notes :as n) (= n.id 101)))", Vec::new())
        .await
        .unwrap();
    assert_eq!(read.row_count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a member can't move a note to a team they're not in, keeping
/// its key, but may update its other columns or assign its team unchanged.
async fn updates_lose_what_the_old_edge_gave() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut one = user(&engine, 1);
    let moved = one
        .query(
            "(plan (update notes (filter (get notes :as e) (= e.id 100)) (set team 20) :as e))",
            Vec::new(),
        )
        .await;
    assert_eq!(state(moved), "42501");
    assert_eq!(notes(&engine).await, [(100, 10)]);
    for q in [
        "(plan (update notes (filter (get notes :as e) (= e.id 100)) (set body \"b\") :as e))",
        "(plan (update notes (filter (get notes :as e) (= e.id 100)) (set team 10) :as e))",
    ] {
        let updated = one.query(q, Vec::new()).await.unwrap();
        assert_eq!(updated.row_count(), 1, "{q}");
    }
    // User 2's team gains user 1, who may then move the note there.
    let mut two = user(&engine, 2);
    two.query(
        "(plan (insert team_members (values (columns i m t) (row 3 1 20)) (columns id member team)))",
        Vec::new(),
    )
    .await
    .unwrap();
    one.query(
        "(plan (update notes (filter (get notes :as e) (= e.id 100)) (set team 20) :as e))",
        Vec::new(),
    )
    .await
    .unwrap();
    assert_eq!(notes(&engine).await, [(100, 20)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
/// Assert a membership row a user writes can't authorize itself: user 1
/// can't join team 20, though the row would put them in it.
async fn edges_between_other_entities_never_count() {
    let dir = tempfile::tempdir().unwrap();
    let engine = database(dir.path()).await;
    let mut one = user(&engine, 1);
    let join = one
        .query(
            "(plan (insert team_members (values (columns i m t) (row 4 1 20)) (columns id member team)))",
            Vec::new(),
        )
        .await;
    assert_eq!(state(join), "42501");
    one.query(
        "(plan (insert team_members (values (columns i m t) (row 5 2 10)) (columns id member team)))",
        Vec::new(),
    )
    .await
    .unwrap();
}
