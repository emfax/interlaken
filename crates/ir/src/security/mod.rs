//! The security core: policies compiled into the IR (ADR-0015 to ADR-0019).
//!
//! Policies come from a [`PolicyProvider`] and are written in a small
//! sublanguage ([`SecExpr`]). Before a query runs, [`secure`] asks the
//! provider for each governed table's residual (the policies partially
//! evaluated for the principal and context), lowers it into IR, and adds
//! `PolicyFilter` barriers above scans and `WriteCheck`s on writes. The
//! optimizer then moves only leakproof predicates below the barriers.
//!
//! [`RlsProvider`] is a Postgres-RLS-style provider whose policies are
//! sublanguage predicates; Cedar follows in I5. [`Closure`] maintains
//! hierarchy closure tables, and [`DatabaseEntities`] reads entity data
//! from the reference interpreter's database.

mod cache;
mod cedar;
mod closure;
mod error;
mod eval;
mod expr;
mod impact;
mod lower;
mod marker;
mod paths;
mod plan;
mod provider;
mod scoped;
mod store;
mod text;

pub use cache::{CacheStats, CachedProvider, ResidualCache, VOLATILE_CONTEXT_FIELDS};
pub use cedar::{
    CedarProvider, GrantRequest, PolicyPart, TYPE_ENTITY, authorize_grant, cedar_schema, condition_types, grant_policy_types,
    policy_parts, policy_resource_types,
};
pub use closure::{Closure, CycleError};
pub use error::SecurityError;
pub use eval::{EntityStore, EvalFailure, ResourceData};
pub use expr::{
    Action, ArithOp, CmpOp, Effect, EntityKey, EntityUid, Mask, Policy, SecExpr, SecValue,
};
pub use impact::{
    Change, ImpactOptions, ImpactReport, forbid_hazard, impact_analysis, impact_analysis_with,
};
pub use marker::{POLICY_ALIAS_PREFIX, is_policy_alias};
pub use paths::{EntityPath, collect_entity_paths};
pub use plan::{POLICY_MASK, secure};
pub use provider::{
    ColumnAccess, CombiningRule, Decision, Dependencies, PartialRequest, PolicyProvider, Request,
    Residual, RlsProvider, SecurityContext, StandardContext,
};
pub use scoped::{ScopedProvider, type_namespace};
pub use store::DatabaseEntities;
pub use text::{parse_policies, parse_sec_expr, print_sec_expr};
