---
id: 0047
title: Entity Types That Act
status: implemented  # proposal | accepted | implemented | superseded
tags: [policies, cedar, security, performance]
feature-flag:
created: 2026-12-20
accepted: 2026-12-20
implemented: 2026-12-20
spec-sections: []
superseded-by:
---

# ADR-0047: Entity Types That Act

## Status

Implemented (2026-12-20). Amends ADR-0042 §1: the generated Cedar schema lists, as principals, only the entity types declared able to act, once any is. Asked for by Terbo, whose Apps' installs got slower with every App installed because Cedar checked every policy with every App's types as principals.

## Summary

- **An entity type can be marked as able to act.** `declare_principal_type` on an entity type's name marks it, where it used to be refused. `drop_principal_type` removes the mark.
- **Once one entity type is marked,** only marked entity types and the principal types with no table are principals. The schema's actions apply to those alone as principals, and a request from any other type is denied, as a request from an undeclared type already is (ADR-0042).
- **A database that marks none keeps today's rule:** every entity type may act.
- **What a residual is cached under includes the schema version,** since what the provider decides depends on the catalog it was built over.

## Context

- **The schema lets every type act.** ADR-0042 generates one action line, `appliesTo { principal: [every type], resource: [every type] }`. The catalog has no notion of which types make requests: a users table and an orders table are both entity types.
- **Cedar checks a policy once for each principal type it could have.** A policy that doesn't fix its principal's type, such as `permit (principal in Role::"rep", action == Action::"read", resource is sales::Order)`, is typechecked with every type as the principal. Membership doesn't fix a type, because Cedar can't know which types belong to a role.
- **So validation grows with the square of the schema.** Each new type adds a principal to every policy that doesn't fix its principal's type, and its namespace usually brings policies of its own. In Terbo, installing sales after parties, places and products validated sets of 119 and 236 policies, each with every type as a principal. Cedar's validator took 132 of the 297 seconds a test spent installing five Apps in a debug build.
- **Embedders know which types act.** Terbo's principals are fixed: `User` and `Service`, which tables back, and `Anonymous` and `Admin`, which none does. No App's type is ever a principal.
- **Strictness costs nothing.** A policy whose principal can't be one of the types that act can never apply, so nothing is lost by not checking it with them.

## Decision

### 1. Marking

- `Session::declare_principal_type(name)` for an entity type marks it as able to act. Marking is recorded in `engine_principal_types`, ADR-0042's table of principal types with no table: a name there that is also an entity type is a mark. Marking an already-marked type changes nothing.
- `Session::drop_principal_type(name)` removes a mark. Dropping the entity type removes its mark, and so does dropping its namespace.
- Declaring an entity type still replaces a principal type with no table of the same name, as ADR-0042 says, and doesn't mark it.
- `Catalog::principal_entities` returns the marked types. `InMemoryCatalog::add_principal_entity` marks one, and refuses a name that isn't a declared entity type.

### 2. The schema and requests

- `cedar::acting_types` returns the types that may act: the marked entity types, or, while none is marked, every entity type, then the principal types with no table.
- The generated schema's action line lists those as principals. Resources are still every entity type.
- The Cedar provider denies a request whose principal's type isn't among them. Before, this applied only to undeclared types.
- Cedar warns about a policy whose principal can never act, and doesn't reject it. So marking can't make the active policies invalid: such a policy keeps validating and stops applying.

### 3. Dumps

`schema_statements` writes `(declare-principal-type T)` for each mark after the entity types, since a mark needs its entity type, and declaring an entity type would remove an earlier one.

### 4. The residual cache

A residual depends on the provider, and the provider on the catalog: which types may act, which entity types exist. The residual cache's key held the policy version, but not the schema version, so after a schema change it could return a residual computed over the old catalog. Marking a type made this visible: a `Doc` that could act before the mark still read its document after it. The engine's policy key, which the cache uses as its policy version, now includes the schema version.

### 5. Testing

- `ir/tests/security_cedar.rs`, `only_marked_types_act`: the schema's principals before and after marking, with every entity type still a resource, and marking a name that isn't an entity type refused.
- `engine/tests/principal_types.rs`, `entity_types_that_may_act`:
  - before any mark, a `Doc` and a `User` both act;
  - after marking `User`, a `Doc` is denied, while users and principal types with no table still act;
  - a policy written for a `Doc` principal still activates and doesn't apply;
  - the mark is dumped after its entity type;
  - dropping the mark lets a `Doc` act again.

## Implementation Phases

- [x] **Phase 1: Marks, the schema and the residual key.**
  *As implemented:*
  - Marks share `engine_principal_types` with principal types with no table, so no catalog table was added and older databases need nothing new.
  - `names_are_exclusive` no longer expects declaring an entity type's name as a principal type to fail.
  - In Terbo, the test installing five Apps in a debug build went from 180 to 159 seconds. Validation was no longer most of it, after ADR-0042's providers were cached per transaction and validated policies remembered (commits `3c1f7e4`, `a536fd9`).
  - Terbo marks `User` and `Service` in its system schema version 28 (Terbo `crates/terbo-db/src/schema.rs`), after every other step of creating a database, since `Service` becomes an entity type in version 20.

## Consequences

### Positive

- Validation no longer grows with every type in the schema, only with the types that act. In Terbo that's 4 principal types in place of every App's types.
- A policy can't let an orders row or a product act, even by mistake.
- Embedders that don't mark anything see no change.

### Negative

- A database that marks a type changes which requests are denied: any principal of an unmarked entity type. An embedder that lets rows of some table make requests must mark that type too.
- A policy that names an unmarked type as its principal activates and silently never applies. Cedar only warns, and the gates don't report Cedar's warnings.

## Alternatives considered

- **`principal is User` in every policy.** Cedar would check one principal type per policy. But every policy writer would have to remember it, and Terbo's role rewriting would have to add it, which is awkward for policies that should also match services.
- **A flag on `EntitySpec`.** It would mark the type as it's declared, but needs a change to the catalog's entity table and the text DDL. Reusing `declare_principal_type` needs neither.
- **A separate list of principal types per action.** More precise, but no embedder needs it.

## Open Questions

- Should the lint gate report Cedar's warnings, such as a policy that can never apply?

## References

- ADR-0042: namespaces and scoped policies, principal types with no table.
- ADR-0019: the residual cache.
- Terbo `crates/terbo-db/src/context.rs`: Terbo's principals.
