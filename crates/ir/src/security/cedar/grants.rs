//! Policy-governed grants (ADR-0046): splitting a policy set into its
//! policies, and deciding whether a principal may grant on a type.
//!
//! - [`policy_parts`] returns each policy of a set with the type its
//!   resource is constrained to, its effect, its actions and its text, so
//!   the engine can tell which policies concern another namespace's types
//!   and route them to that namespace's decisions.
//! - [`authorize_grant`] evaluates a `grant` request against grant
//!   policies: the principal (with its ancestors), `Action::"grant"`, the
//!   type as an entity of the built-in type `Type`, and a context naming
//!   the kind of grant, its actions and the namespace it comes from.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use cedar_policy::{
    ActionConstraint, Authorizer, Context, Decision, Effect, Entities, Entity, EntityUid as CedarUid,
    PolicySet, Request, ResourceConstraint, RestrictedExpression,
};

use super::schema::{from_cedar, to_cedar};
use crate::security::error::SecurityError;
use crate::security::EntityUid;

/// The built-in entity type naming types in grant policies.
pub const TYPE_ENTITY: &str = "Type";

/// One policy of a set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyPart {
    /// The entity type its resource is constrained to (`crm.Contact`), or
    /// `None` if it constrains it to no type.
    pub resource_type: Option<String>,
    /// Whether it's a `forbid`.
    pub forbid: bool,
    /// The actions it names, by id (`read`), or `*` for any action.
    pub actions: Vec<String>,
    /// Its Cedar text.
    pub text: String,
}

/// Return the policies of `policies`, in order.
///
/// # Errors
///
/// Returns [`SecurityError::Invalid`] if the policies don't parse.
pub fn policy_parts(policies: &str) -> Result<Vec<PolicyPart>, SecurityError> {
    let set = PolicySet::from_str(policies)
        .map_err(|e| SecurityError::Invalid(format!("Cedar policies: {e}")))?;
    Ok(set
        .policies()
        .map(|policy| {
            let resource_type = match policy.resource_constraint() {
                ResourceConstraint::Is(ty) | ResourceConstraint::IsIn(ty, _) => {
                    Some(from_cedar(&ty.to_string()))
                }
                ResourceConstraint::Eq(uid) | ResourceConstraint::In(uid) => {
                    Some(from_cedar(&uid.type_name().to_string()))
                }
                ResourceConstraint::Any => None,
            };
            let actions = match policy.action_constraint() {
                ActionConstraint::Any => vec!["*".to_owned()],
                ActionConstraint::Eq(uid) => vec![uid.id().unescaped().to_owned()],
                ActionConstraint::In(uids) => {
                    uids.iter().map(|u| u.id().unescaped().to_owned()).collect()
                }
            };
            PolicyPart {
                resource_type,
                forbid: policy.effect() == Effect::Forbid,
                actions,
                text: policy.to_string(),
            }
        })
        .collect())
}

/// Return the entity types `policy`, one Cedar policy, reads beyond its
/// resource constraint: the types whose attributes its condition reads,
/// whose memberships it tests (`in`), that it tests for (`is`) or names as
/// entities, and the group its principal constraint names (ADR-0046 §1).
///
/// `references(ty, attr)` returns the type attribute `attr` of `ty` refers
/// to, so paths such as `resource.company.name` are followed; a path whose
/// type isn't known (an unconstrained principal's) isn't.
///
/// # Errors
///
/// Returns [`SecurityError::Invalid`] if the policy doesn't parse.
pub fn condition_types(
    policy: &str,
    resource: Option<&str>,
    references: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<Vec<String>, SecurityError> {
    let policy = cedar_policy::Policy::from_str(policy)
        .map_err(|e| SecurityError::Invalid(format!("Cedar policy: {e}")))?;
    let mut out = Vec::new();
    let principal = match policy.principal_constraint() {
        cedar_policy::PrincipalConstraint::Is(ty) => Some(from_cedar(&ty.to_string())),
        cedar_policy::PrincipalConstraint::IsIn(ty, group) => {
            out.push(from_cedar(&group.type_name().to_string()));
            Some(from_cedar(&ty.to_string()))
        }
        cedar_policy::PrincipalConstraint::Eq(uid) => Some(from_cedar(&uid.type_name().to_string())),
        cedar_policy::PrincipalConstraint::In(group) => {
            out.push(from_cedar(&group.type_name().to_string()));
            None
        }
        cedar_policy::PrincipalConstraint::Any => None,
    };
    let json = policy
        .to_json()
        .map_err(|e| SecurityError::Invalid(format!("Cedar policy: {e}")))?;
    let walk = Walk { principal: principal.as_deref(), resource, references };
    if let Some(conditions) = json.get("conditions") {
        walk.value(conditions, &mut out);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Walking a policy's JSON form for the types it reads.
struct Walk<'a> {
    /// The principal's type, if constrained to one.
    principal: Option<&'a str>,
    /// The resource's type, if constrained to one.
    resource: Option<&'a str>,
    /// The type an attribute refers to.
    references: &'a dyn Fn(&str, &str) -> Option<String>,
}

impl Walk<'_> {
    /// Record what `v` reads into `out`, returning its entity type if known.
    fn value(&self, v: &serde_json::Value, out: &mut Vec<String>) -> Option<String> {
        use serde_json::Value;
        match v {
            Value::Array(items) => {
                for item in items {
                    self.value(item, out);
                }
                None
            }
            Value::Object(map) => {
                if let Some(var) = map.get("Var").and_then(Value::as_str) {
                    return match var {
                        "principal" => self.principal.map(str::to_owned),
                        "resource" => self.resource.map(str::to_owned),
                        _ => None,
                    };
                }
                if let Some(entity) = map.get("Value").and_then(|v| v.get("__entity")) {
                    let ty = entity.get("type").and_then(Value::as_str).map(from_cedar);
                    out.extend(ty.clone());
                    return ty;
                }
                if let Some(access) = map.get(".").or_else(|| map.get("has")) {
                    let ty = access.get("left").and_then(|l| self.value(l, out));
                    let attr = access.get("attr").and_then(Value::as_str);
                    let ty = ty?;
                    out.push(ty.clone());
                    return map.contains_key(".").then(|| (self.references)(&ty, attr?)).flatten();
                }
                if let Some(test) = map.get("is") {
                    if let Some(left) = test.get("left") {
                        self.value(left, out);
                    }
                    if let Some(ty) = test.get("entity_type").and_then(Value::as_str) {
                        out.push(from_cedar(ty));
                    }
                    if let Some(group) = test.get("in") {
                        let ty = self.value(group, out);
                        out.extend(ty);
                    }
                    return None;
                }
                if let Some(test) = map.get("in") {
                    if let Some(left) = test.get("left") {
                        self.value(left, out);
                    }
                    if let Some(right) = test.get("right") {
                        let ty = self.value(right, out);
                        out.extend(ty);
                    }
                    return None;
                }
                for item in map.values() {
                    self.value(item, out);
                }
                None
            }
            _ => None,
        }
    }
}

/// Return, for each policy of a grant set, the type it grants on: the id
/// of the `Type` entity its resource equals (`crm.Contact`), or `None` if
/// it isn't constrained to one type.
///
/// # Errors
///
/// Returns [`SecurityError::Invalid`] if the policies don't parse.
pub fn grant_policy_types(policies: &str) -> Result<Vec<Option<String>>, SecurityError> {
    let set = PolicySet::from_str(policies)
        .map_err(|e| SecurityError::Invalid(format!("Cedar grant policies: {e}")))?;
    Ok(set
        .policies()
        .map(|policy| match policy.resource_constraint() {
            ResourceConstraint::Eq(uid) if uid.type_name().to_string() == TYPE_ENTITY => {
                Some(from_cedar(uid.id().unescaped()))
            }
            _ => None,
        })
        .collect())
}

/// A `grant` request (ADR-0046 §1).
#[derive(Clone, Debug)]
pub struct GrantRequest<'a> {
    /// Who applies the change.
    pub principal: &'a EntityUid,
    /// The principal's ancestors, such as the roles it's in.
    pub ancestors: &'a [EntityUid],
    /// The type granted on (`crm.Contact`).
    pub ty: &'a str,
    /// `permit`, `forbid`, `membership` or `condition`.
    pub kind: &'a str,
    /// The actions granted, by id, or `*` for any.
    pub actions: &'a [String],
    /// The namespace the grant comes from.
    pub from: &'a str,
}

/// Return a Cedar error as [`SecurityError::Invalid`].
fn invalid(what: &str, e: impl std::fmt::Display) -> SecurityError {
    SecurityError::Invalid(format!("grant {what}: {e}"))
}

/// Return the Cedar UID of `uid`.
fn uid(uid: &EntityUid) -> Result<CedarUid, SecurityError> {
    super::provider::cedar_uid(uid)
}

/// Return whether `policies` permit `request`. Grant policies are parsed
/// but not validated against the schema: `Type` and `Action::"grant"`
/// aren't entity types or actions of tables.
///
/// # Errors
///
/// Returns [`SecurityError::Invalid`] if the policies don't parse or the
/// request can't be built.
pub fn authorize_grant(policies: &str, request: &GrantRequest<'_>) -> Result<bool, SecurityError> {
    let set = PolicySet::from_str(policies).map_err(|e| invalid("policies", e))?;
    let principal = uid(request.principal)?;
    let parents: HashSet<CedarUid> = request.ancestors.iter().map(uid).collect::<Result<_, _>>()?;
    let mut entities = vec![Entity::new_no_attrs(principal.clone(), parents)];
    for ancestor in request.ancestors {
        entities.push(Entity::new_no_attrs(uid(ancestor)?, HashSet::new()));
    }
    let resource = CedarUid::from_str(&format!("{TYPE_ENTITY}::{:?}", to_cedar(request.ty)))
        .map_err(|e| invalid("type", e))?;
    entities.push(Entity::new_no_attrs(resource.clone(), HashSet::new()));
    let action = CedarUid::from_str("Action::\"grant\"").map_err(|e| invalid("action", e))?;
    let actions = request
        .actions
        .iter()
        .map(|a| {
            CedarUid::from_str(&format!("Action::{a:?}"))
                .map(RestrictedExpression::new_entity_uid)
                .map_err(|e| invalid("action", e))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let context = Context::from_pairs(HashMap::from([
        ("kind".to_owned(), RestrictedExpression::new_string(request.kind.to_owned())),
        ("actions".to_owned(), RestrictedExpression::new_set(actions)),
        ("from".to_owned(), RestrictedExpression::new_string(request.from.to_owned())),
    ]))
    .map_err(|e| invalid("context", e))?;
    let entities = Entities::from_entities(entities, None).map_err(|e| invalid("entities", e))?;
    let request = Request::new(principal, action, resource, context, None).map_err(|e| invalid("request", e))?;
    Ok(Authorizer::new().is_authorized(&request, &set, &entities).decision() == Decision::Allow)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Assert parts carry their type, effect, actions and text.
    #[test]
    fn parts() {
        let parts = policy_parts(
            r#"permit (principal, action in [Action::"read", Action::"update"], resource is crm::Contact);
forbid (principal, action, resource is app::Todo) when { principal has x };"#,
        )
        .unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].resource_type.as_deref(), Some("crm.Contact"));
        assert!(!parts[0].forbid);
        assert_eq!(parts[0].actions, ["read", "update"]);
        assert!(parts[1].forbid && parts[1].actions == ["*"]);
        assert!(policy_parts(&parts[1].text).is_ok(), "{}", parts[1].text);
    }

    /// Assert a grant policy decides by principal, ancestors, kind and
    /// actions.
    #[test]
    fn grants() {
        let policies = r#"permit (principal in Role::"crm/admin", action == Action::"grant", resource == Type::"crm::Contact")
  when { ["permit", "membership"].contains(context.kind) };
forbid (principal, action == Action::"grant", resource == Type::"crm::Contact")
  when { context.actions.contains(Action::"delete") };"#;
        let user = EntityUid::long("User", 1);
        let admin = [EntityUid::str("Role", "crm/admin")];
        let allowed = |ancestors: &[EntityUid], kind: &str, action: &str| {
            let actions = [action.to_owned()];
            let request = GrantRequest { principal: &user, ancestors, ty: "crm.Contact", kind, actions: &actions, from: "app" };
            authorize_grant(policies, &request).unwrap()
        };
        assert!(allowed(&admin, "permit", "read"));
        assert!(!allowed(&[], "permit", "read"), "not in the role");
        assert!(!allowed(&admin, "condition", "read"), "not that kind");
        assert!(!allowed(&admin, "permit", "delete"), "forbidden actions");
        assert_eq!(grant_policy_types(policies).unwrap(), [Some("crm.Contact".to_owned()), Some("crm.Contact".to_owned())]);
    }

    /// Assert conditions report the types they read, following reference
    /// attributes.
    #[test]
    fn conditions() {
        let references = |ty: &str, attr: &str| {
            (ty == "app.Todo" && attr == "company").then(|| "parties.Company".to_owned())
        };
        let types = |policy: &str| condition_types(policy, Some("app.Todo"), &references).unwrap();
        assert_eq!(
            types(r#"permit (principal, action, resource is app::Todo) when { resource.company.name == "x" };"#),
            ["app.Todo", "parties.Company"]
        );
        assert_eq!(
            types(r#"permit (principal, action, resource is app::Todo) when { principal in resource.company };"#),
            ["app.Todo", "parties.Company"]
        );
        assert_eq!(
            types(r#"permit (principal in parties::Company::"7", action, resource is app::Todo) when { resource is crm::C };"#),
            ["crm.C", "parties.Company"]
        );
        assert!(types(r#"permit (principal, action, resource is app::Todo) when { principal.email == "x" };"#).is_empty());
    }
}

