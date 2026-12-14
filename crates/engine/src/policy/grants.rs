//! Policy-governed grants (ADR-0046): what a change grants on other
//! namespaces' types, whether its principal may grant it, and the record
//! of grants accepted.
//!
//! A change grants on a type when it adds a policy whose resource is of
//! that type (`permit` or `forbid`), a condition reading its attributes or
//! memberships (`condition`), a membership into it (`membership`), or a
//! reference to it from an entity attribute or foreign key (`condition`).
//! A namespace's own types need no grant. Another namespace's need the
//! applying principal to be `admin`, to own that namespace, or to be
//! permitted `Action::"grant"` on the type by the grant policies: the set
//! `grants:N` for `N`'s types, with the database-wide set `grants`.

use interlaken_ir::catalog::Catalog;
use interlaken_ir::Ident;
use interlaken_ir::security::{EntityUid, GrantRequest, authorize_grant, condition_types, grant_policy_types, policy_parts};
use interlaken_storage::Txn;
use interlaken_storage::catalog::{self, ColumnDef, TableDef};
use interlaken_storage::encoding::{ColumnType, Datum};
use interlaken_storage::rows;

use super::document::PolicyLanguage;
use crate::EngineError;

/// The record of grants accepted (ADR-0046 §1).
pub(crate) const GRANTS_TABLE: &str = "engine_grants";
/// The database-wide grant policies' scope; only `admin` changes it.
pub const DATABASE_GRANTS: &str = "grants";
/// The prefix of a namespace's grant policies' scope.
const GRANTS_PREFIX: &str = "grants:";

/// Return the scope of namespace `namespace`'s grant policies.
#[must_use]
pub fn grants_scope(namespace: &str) -> String {
    format!("{GRANTS_PREFIX}{namespace}")
}

/// What a policy scope is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScopeKind<'a> {
    /// A namespace's policies.
    Namespace(&'a str),
    /// A namespace's grant policies.
    Grants(&'a str),
    /// The database-wide grant policies.
    DatabaseGrants,
}

impl<'a> ScopeKind<'a> {
    /// Classify `scope`.
    pub(crate) fn of(scope: &'a str) -> Self {
        if scope == DATABASE_GRANTS {
            Self::DatabaseGrants
        } else if let Some(namespace) = scope.strip_prefix(GRANTS_PREFIX) {
            Self::Grants(namespace)
        } else {
            Self::Namespace(scope)
        }
    }

    /// The namespace whose owner changes the scope, or `None` if only
    /// `admin` does.
    pub(crate) fn owner(self) -> Option<&'a str> {
        match self {
            Self::Namespace(n) | Self::Grants(n) => Some(n),
            Self::DatabaseGrants => None,
        }
    }
}

/// Return whether `scope` holds grant policies, not request policies.
pub(crate) fn is_grants(scope: &str) -> bool {
    !matches!(ScopeKind::of(scope), ScopeKind::Namespace(_))
}

/// Return the namespace of entity type `ty`, or `None` for a type in `public`.
pub(crate) fn type_namespace(ty: &str) -> Option<&str> {
    ty.split_once('.').map(|(namespace, _)| namespace)
}

/// One grant a change needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Wanted {
    /// The type granted on (`crm.Contact`).
    pub(crate) ty: String,
    /// `permit`, `forbid`, `membership` or `condition`.
    pub(crate) kind: &'static str,
    /// The actions granted, by id, or `*` for any.
    pub(crate) actions: Vec<String>,
}

impl Wanted {
    /// A grant of `kind` on `ty` naming no actions.
    pub(crate) fn of(ty: &str, kind: &'static str) -> Self {
        Self {
            ty: ty.to_owned(),
            kind,
            actions: Vec::new(),
        }
    }
}

/// Return the grants namespace `scope`'s set `body` needs, checking each
/// policy constrains its resource to a type in a namespace (ADR-0046).
/// RLS policies stay confined to the namespace's own types (ADR-0042).
///
/// # Errors
///
/// Returns [`EngineError::Invalid`] naming a policy that constrains its
/// resource to no type or to a type in `public`, or the parse error.
pub(crate) fn wanted_for_policies(
    language: PolicyLanguage,
    scope: &str,
    body: &str,
    catalog: &dyn Catalog,
) -> Result<Vec<Wanted>, EngineError> {
    if language == PolicyLanguage::Rls {
        super::scopes::check_confined(language, scope, body)?;
        return Ok(Vec::new());
    }
    let references = |ty: &str, attr: &str| {
        catalog
            .entity_by_name(&Ident::new(ty))
            .and_then(|entity| entity.attribute(attr).and_then(|a| a.references.as_ref().map(ToString::to_string)))
    };
    let invalid = |what: String| EngineError::Invalid(format!("a policy for namespace {scope} {what}"));
    let mut wanted = Vec::new();
    for part in policy_parts(body)? {
        let Some(ty) = part.resource_type.as_deref() else {
            return Err(invalid("must constrain its resource to a type".into()));
        };
        match type_namespace(ty) {
            None => return Err(invalid(format!("can't concern {ty}: policies on public types belong in the baseline"))),
            Some(namespace) if namespace != scope => wanted.push(Wanted {
                ty: ty.to_owned(),
                kind: if part.forbid { "forbid" } else { "permit" },
                actions: part.actions.clone(),
            }),
            Some(_) => {}
        }
        for read in condition_types(&part.text, Some(ty), &references)? {
            if type_namespace(&read).is_some_and(|n| n != scope) && read != ty {
                wanted.push(Wanted::of(&read, "condition"));
            }
        }
    }
    wanted.dedup();
    Ok(wanted)
}

/// Check a grant set `body` for `scope`: it parses as Cedar, and unless
/// `admin` applies it, a namespace's grant policies name only that
/// namespace's types.
///
/// # Errors
///
/// Returns [`EngineError::Invalid`] or [`EngineError::PermissionDenied`].
pub(crate) fn check_grant_set(language: PolicyLanguage, scope: &str, body: &str, admin: bool) -> Result<(), EngineError> {
    if language != PolicyLanguage::Cedar {
        return Err(EngineError::Invalid("grant policies are written in Cedar".into()));
    }
    let types = grant_policy_types(body)?;
    if admin {
        return Ok(());
    }
    match ScopeKind::of(scope) {
        ScopeKind::Grants(namespace) => {
            for ty in types {
                if ty.as_deref().and_then(type_namespace) != Some(namespace) {
                    return Err(EngineError::PermissionDenied(format!(
                        "grant policies for namespace {namespace} must each name one of its types (resource == Type::\"{namespace}::...\")"
                    )));
                }
            }
            Ok(())
        }
        _ => Err(EngineError::PermissionDenied("the database-wide grant policies require the admin privilege".into())),
    }
}

/// Who applies a change.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Applier<'a> {
    /// The session's principal.
    pub(crate) principal: &'a EntityUid,
    /// Whether it has the `admin` privilege.
    pub(crate) admin: bool,
}

/// Check that `applier` may grant each of `wanted` from namespace `from`,
/// and record those on other namespaces' types when `record` is set.
///
/// # Errors
///
/// Returns [`EngineError::PermissionDenied`] (SQLSTATE `42501`) naming the
/// first grant refused, or a storage error.
pub(crate) async fn check(
    txn: &Txn,
    catalog: &dyn Catalog,
    applier: Applier<'_>,
    from: &str,
    wanted: &[Wanted],
    record: bool,
) -> Result<(), EngineError> {
    let mut ancestors = None;
    for want in wanted {
        let Some(namespace) = type_namespace(&want.ty) else {
            if !applier.admin {
                return Err(EngineError::PermissionDenied(format!(
                    "granting {} on {} requires the admin privilege",
                    want.kind, want.ty
                )));
            }
            continue;
        };
        if namespace == from {
            continue;
        }
        let allowed = applier.admin
            || crate::catalog::owns(txn, applier.principal, namespace).await?
            || {
                if ancestors.is_none() {
                    ancestors = Some(crate::authz::load_principal(txn, catalog, applier.principal).await?.ancestors);
                }
                let policies = format!(
                    "{}\n{}",
                    super::scopes::load_scope(txn, &grants_scope(namespace)).await?.body,
                    super::scopes::load_scope(txn, DATABASE_GRANTS).await?.body,
                );
                authorize_grant(
                    &policies,
                    &GrantRequest {
                        principal: applier.principal,
                        ancestors: ancestors.as_deref().unwrap_or_default(),
                        ty: &want.ty,
                        kind: want.kind,
                        actions: &want.actions,
                        from,
                    },
                )?
            };
        if !allowed {
            let actions = if want.actions.is_empty() {
                String::new()
            } else {
                format!(" of {}", want.actions.join(", "))
            };
            return Err(EngineError::PermissionDenied(format!(
                "{} may not grant {}{actions} on {} from namespace {from}: the grant policies of namespace {namespace} don't permit it",
                applier.principal, want.kind, want.ty
            )));
        }
        if record {
            record_grant(txn, from, want, applier.principal).await?;
        }
    }
    Ok(())
}

/// Return the grants table, creating it in a database made before ADR-0046.
async fn grants_table(txn: &Txn) -> Result<TableDef, EngineError> {
    if let Some(table) = catalog::table(txn, GRANTS_TABLE).await? {
        return Ok(table);
    }
    let text = |n: &str| ColumnDef::new(n, ColumnType::Text).not_null();
    Ok(catalog::create_table(
        txn,
        catalog::TableSpec {
            name: GRANTS_TABLE.into(),
            columns: vec![
                text("scope"),
                text("type"),
                text("kind"),
                text("actions"),
                text("principal"),
                ColumnDef::new("at", ColumnType::Int8).not_null(),
            ],
            primary_key: vec!["scope".into(), "type".into(), "kind".into(), "actions".into()],
            backup: Default::default(),
        },
    )
    .await?)
}

/// Record that `principal` granted `want` from `scope`, now.
async fn record_grant(txn: &Txn, scope: &str, want: &Wanted, principal: &EntityUid) -> Result<(), EngineError> {
    let table = grants_table(txn).await?;
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX));
    let key = vec![
        Datum::Text(scope.to_owned()),
        Datum::Text(want.ty.clone()),
        Datum::Text(want.kind.to_owned()),
        Datum::Text(want.actions.join(",")),
    ];
    let mut row = key.clone();
    row.push(Datum::Text(principal.to_string()));
    row.push(Datum::Int8(at));
    if !rows::update(txn, &table, &key, row.clone()).await? {
        rows::insert(txn, &table, row).await?;
    }
    Ok(())
}

/// One recorded grant (ADR-0046 §1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    /// The namespace the grant comes from.
    pub scope: String,
    /// The type granted on.
    pub ty: String,
    /// `permit`, `forbid`, `membership` or `condition`.
    pub kind: String,
    /// The actions granted, comma-separated, if any.
    pub actions: String,
    /// Who applied it.
    pub principal: String,
    /// When, in microseconds since the Unix epoch.
    pub at: i64,
}

/// Return every recorded grant.
///
/// # Errors
///
/// Returns a storage error.
pub async fn grants(txn: &Txn) -> Result<Vec<Grant>, EngineError> {
    let Some(table) = catalog::table(txn, GRANTS_TABLE).await? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let mut scan = rows::RowScan::all();
    loop {
        let batch = rows::scan(txn, &table, &scan).await?;
        for row in batch.rows {
            let text = |i: usize| match row.get(i) {
                Some(Datum::Text(s)) => Ok(s.clone()),
                _ => Err(EngineError::Catalog("malformed grant row".into())),
            };
            out.push(Grant {
                scope: text(0)?,
                ty: text(1)?,
                kind: text(2)?,
                actions: text(3)?,
                principal: text(4)?,
                at: match row.get(5) {
                    Some(Datum::Int8(at)) => *at,
                    _ => return Err(EngineError::Catalog("malformed grant row".into())),
                },
            });
        }
        match batch.resume {
            Some(resume) => scan.resume = Some(resume),
            None => return Ok(out),
        }
    }
}
