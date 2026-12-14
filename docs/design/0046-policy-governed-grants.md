---
id: 0046
title: Policy-Governed Grants
status: accepted  # proposal | accepted | implemented | superseded
tags: [policies, namespaces, cedar, security]
feature-flag:
created: 2026-12-13
accepted: 2026-12-13
implemented:
spec-sections: []
superseded-by:
---

# ADR-0046: Policy-Governed Grants

## Status

Accepted (2026-12-13). §4's memberships from several namespaces revised on 2026-12-14: one closure over every source's edges, mirrored in each source's closure table, in place of per-source closures unioned when read. Replaces ADR-0042 §4's confinement and narrows §3's rule on DDL across namespaces. Asked for by Terbo ADR-0035 (the Platform's customers editing their own parties records) and Terbo ADR-0038 (granting across Apps).

## Summary

Who may grant access to a type is decided by policies, not by which namespace the policy lives in:

- **Granting is an action.** Adding a policy that concerns a type, or a membership into it, is a `grant` on that type by the principal making the change. It's checked against **grant policies** before the change is accepted.
- **A type's grant policies are its owner's to write.** By default only the owning namespace's owner grants on its types, which is today's behaviour. The owner widens or narrows that with ordinary Cedar: "anyone holding `Role::"parties/admin"` may grant on `parties::Company`".
- **`admin` grants on everything,** and can give anyone the right to grant.
- **Policies on a type are decided together,** wherever they live: a request on a resource of type `N::T` is decided by the baseline, `N`'s set, and every other set's policies on `N::T`, permit-unless-forbid.
- **Nothing a set adds circumvents existing policies.** Widening access to another namespace's types is always a checked grant, a set never removes, replaces or redefines another namespace's types, memberships or policies, and an owner's `forbid` still wins over any other set's `permit`.
- **Memberships between the same pair of types may come from several namespaces,** and their edges combine.

## Context

- **Confinement treats namespaces as boundaries** (ADR-0042 §4): `N`'s policies may only concern `N`'s types. An embedder whose namespaces are modules of one application (Terbo's Apps) can't let one module grant access to another's data, even when the data's owner wants it to. Terbo's Platform needs exactly that: `platform-api` lets an org's managers edit their company in `parties`.
- **What really needs protecting is who may grant,** not where a policy is stored. Without confinement and with nothing in its place, any namespace's owner could grant itself every table. With a grant check, the type's owner decides who may grant, and the check uses the identity of whoever applies the change.
- **Memberships grant too.** A membership into `parties::Company` makes `principal in resource` true for its members wherever a policy tests it. Today a namespace may declare a membership into another's type if it owns both (ADR-0042 §3). An embedder that runs everything as one owner can't tell who asked for it.
- **One membership per pair** (ADR-0017) means a second namespace's `User in parties::Company` is refused outright, so the first to declare it decides who acts for every company (Terbo's ADR-0035 spike, `crates/terbo-parties/tests/memberships_spike.rs`).

## Decision

### 1. The `grant` action

Changing a policy set, or declaring or dropping a membership, is checked as a Cedar request for each type it concerns:

| | |
| --- | --- |
| **principal** | the session's principal applying the change: the user installing, not a service acting for them |
| **action** | `Action::"grant"` |
| **resource** | the type, as an entity of the built-in type `Type`: `Type::"parties::Company"` |
| **context** | `kind` (`permit`, `forbid`, `membership`, `condition`), `actions` (the actions a permit or forbid names), `from` (the namespace whose set or membership it is) |

- **What a policy concerns:** every type its resource constraint could match, and every type whose attributes or memberships its condition reads. A condition that reads another type's attributes reveals them, so reading is granting too, with `kind = "condition"`.
- **Memberships:** declaring `M in G` concerns `G` (`kind = "membership"`). Being a member type grants nothing.
- **A namespace's own types** pass without a check for its owner, so existing policy sets keep working unchanged.
- **Refusals** fail the whole change with `42501`, naming the type and the action. Nothing is half-applied.
- **Each accepted grant is recorded,** with who applied it and when, in `engine_grants(scope, type, kind, actions, principal, at)`.

### 2. Grant policies

- **A new scope per namespace,** `grants:N`, holds the grant policies for `N`'s types. Only `N`'s owner (or `admin`) changes it. It's also checked like other policies: a grant policy naming another namespace's type needs `grant` on that type.
- **The default,** with no grant policies, is that only `N`'s owner and `admin` may grant on `N`'s types.
- **Examples:**

  ```cedar
  // parties' grants: its admins may let other Apps read companies and
  // declare memberships into them; nobody but the owner may permit writes.
  permit (principal in Role::"parties/admin", action == Action::"grant", resource == Type::"parties::Company")
    when { ["permit", "membership", "condition"].contains(context.kind) };
  forbid (principal, action == Action::"grant", resource == Type::"parties::Company")
    when { context.kind == "permit" && context.actions.containsAny([Action::"delete"]) };
  ```

- **A database-wide grants set,** scope `grants`, applies to every type, like the baseline. Only `admin` changes it. An embedder keeps its own overrides there, so they survive an owner replacing `grants:N`: Terbo's root granting a role the right to grant on another App's types (Terbo ADR-0038).
- **`admin` always may grant,** and may write any namespace's grant policies, including granting someone else the right to grant (`permit (principal == User::"…", action == Action::"grant", resource in …)`). A grant policy's `forbid` doesn't bind `admin`.

### 3. Effective policies

ADR-0042 §4's rule, "a request on a resource in `N` is decided by the baseline together with `N`'s set", becomes:

- **A request on a resource of type `N::T`** is decided by the baseline, `N`'s set, and the policies of every other set whose resource constraint could match `N::T`, permit-unless-forbid.
- **A forbid in any of them denies.** So `N`'s owner keeps the last word over its own types: another set's `permit` can never override `N`'s `forbid`.
- **Providers** are built per type from those sets and cached by the versions of every set that contributes. An index from type to contributing sets is kept with the catalog.
- **Staleness and proposals:** a change to `M`'s set makes stale the proposals of every namespace whose types `M`'s policies concern, and its impact analysis covers them.

### 4. Not circumventing existing policies

A namespace may add any types, memberships and policies of its own, but nothing it adds may get round the policies already in place. Every way it widens access to another namespace's types is a grant (§1), and beyond that it can't alter what another has:

- **Types, tables and memberships** are created only in the changing namespace, as now (ADR-0042 §1). Another namespace's are named only by reference.
- **Policy sets** are replaced per scope. A namespace's set never contains, removes or overrides another's policies.
- **Forbids always bind.** Permit-unless-forbid means no permit from any set overrides a `forbid` from the owner's set or the baseline (§3).
- **Impact analysis shows the widening.** A proposal adding policies on another namespace's types reports, per type, which principals and actions gain access, so whoever applies it sees what it adds to what existed (ADR-0030).
- **Memberships between the same pair of types from several namespaces** combine: `User in parties::Company` from `api` and from `portal` are two edge sources, and `principal in resource` is true through either. Each is dropped only by its own namespace. This replaces the one-per-pair rule for memberships from different namespaces. Within one namespace a pair is still declared once.
- **One closure, mirrored** (revised 2026-12-14): the closure of a pair is one, over every source's edges. Each source names its own closure table, and every edge change, from any source, is written to each of them alike, so any is complete; the first source's is read. Closures can't be kept per source: a path may use edges from several sources, so no source's table could hold its own count consistently as edges come and go, and per-combination composition would need a closure for every combination. A new source's closure table starts as a copy of the first's, then its own edges are counted. A dropped source's edges are taken out of every closure first, so the others keep only their own paths. Each edge change writes one table per source.
- **Composed memberships** (ADR-0017) are per pair, as before: they're kept by the same mirrored closures, and a pair a composition needs is declared once by any namespace.

### 5. DDL across namespaces

ADR-0042 §3's "DDL that crosses namespaces needs ownership of both" becomes: needs ownership of the namespace the object is created in, and `grant` on the other's types for the kind of reference:

- a membership into another's type: `kind = "membership"`;
- a foreign key to another's table, or an entity attribute referencing another's type: `kind = "condition"`, since it reveals whether a row exists.

### 6. Revoking

- **Grants already accepted stay** when the right to grant is later withdrawn. The recorded grants (§1) list them with who applied them.
- **`admin` may revoke** one, which removes the policies or membership it covers from their set as a proposal (ADR-0030), so the owner of that set sees and verifies the change.

### 7. Testing

- **Grant checks:** an owner of `M` without `grant` on `N::T` can't add a permit on it, a condition reading its attributes, a membership into it or a foreign key to it; with a grant policy naming them, they can, for exactly the kinds and actions allowed; `admin` always can; a refused change applies nothing.
- **Effective policies:** `M`'s permit on `N::T` allows a request; `N`'s forbid overrides it; removing `M`'s set removes its effect, and its cached provider is rebuilt.
- **Memberships from two namespaces** combine, compose, and drop independently.
- **Revoking** proposes the removal in the right set.
- **Existing sets** with only their own types validate and behave as before.

## Implementation Phases

- [x] **Phase 1: Grants** - The `grant` request and its context, `Type` entities, `grants:N` scopes with the owner-only default, `admin`'s override, the record of grants, the checks on policy changes, memberships and foreign keys, and refusals. Confinement is lifted only for changes that pass.

  *As implemented (2026-12-13):*
  - **Cedar side** (`interlaken_ir::security`, `cedar/grants.rs`):
    - `policy_parts` splits a set into its policies, each with its resource type, effect, actions and text.
    - `condition_types` lists the types a policy reads beyond its resource. It follows paths from `resource`, and from a `principal` constrained to a type, through reference attributes. It also counts `in`, `is`, `has`, entity literals and the principal constraint's group. An unconstrained principal's attributes aren't followed.
    - `authorize_grant` evaluates the `grant` request with the principal's ancestors and the context, using Cedar's authorizer without schema validation.
  - **What a namespace's set may hold:**
    - Each policy must constrain its resource to a type in a namespace. An unconstrained resource, or a public type (whose policies belong in the baseline), fails the validation gate.
    - Public types read in conditions need no grant.
    - RLS sets stay confined to their own types.
  - **When grants are checked:** as the session's principal, at verification (not recorded) and at activation (recorded). `admin`, or the owner of the type's namespace, passes. Anyone else needs the grant policies of `grants:N` and `grants` to permit it. A refusal is `42501` and applies nothing.
  - **Grant policies** are scopes in the scopes table, submitted with `submit_scoped_policies("grants:N" | "grants")`.
    - `grants:N` is changed by `N`'s owner, and each of its policies must be `resource == Type::"N::T"` for one of `N`'s types, unless `admin` applies it.
    - `grants` is `admin`'s.
    - Dropping a namespace drops its `grants:N`.
  - **Memberships:**
    - Declared by the owner of the edges' and closure's namespace. A group in another namespace is a `membership` grant. The member type grants nothing.
    - Dropped by the owner of the edges' namespace.
  - **Foreign keys and entity attributes:**
    - A foreign key to another namespace's table is a `condition` grant on the types declared over that table. If no type is declared over it, it needs that table's owner.
    - An entity attribute referencing another namespace's type is a `condition` grant.
  - **The record:** `engine_grants` is keyed by scope, type, kind and actions, and keeps the latest principal and time. `Session::recorded_grants` reads it.
  - **Granting as someone else** (added 2026-12-14): `Session::set_grantor(Some(principal))` makes grant checks use that principal, with its ancestors and owned namespaces, instead of the session's. The session's `admin` privilege doesn't pass the checks for it, and grants are recorded as the grantor's. Only an `admin` session may set one. An embedder applies a change with its own session and grants as the person it's applying it for: Terbo installs Apps through its admin session and grants as the installing user (Terbo ADR-0038).
  - **Tests:** `crates/engine/tests/grants.rs` (6 tests); `scoped_policies.rs`'s confinement test now expects `42501` for another namespace's type.
- [x] **Phase 2: Effective policies across sets** - Per-type providers from every contributing set, the type-to-sets index, cache keys, staleness and impact analysis across scopes.

  *As implemented (2026-12-13):*
  - **Routing:** `effective` sends each Cedar policy to the namespace of its resource type. Namespace `N`'s provider is the baseline, `N`'s set, and every other set's policies on `N`'s types. Grant scopes never decide requests.
  - **No separate type-to-sets index:** routing is recomputed whenever a provider is built. Providers were already cached by the versions of every set, so that key covers every contributing set.
  - **Staleness:** activating a set supersedes pending proposals for its own scope, and for the namespaces its permits and forbids concern. Policies that only read another namespace's types in conditions don't supersede that namespace's proposals.
  - **Impact analysis** compares the whole effective providers, so it covers the other namespaces' types.
- [x] **Phase 3: Memberships from several namespaces** - Per-source edges, one mirrored closure, independent drops.

  *As implemented (2026-12-14):*
  - **Catalog:** the first source of a pair stays in `engine_memberships`; others are in `engine_membership_mirrors` (keyed by member, group and edges table), created on first use so older databases need no migration. `Catalog::membership_sources` returns them, the first first, and `all_membership_sources` every one. `membership` and `memberships_of` still return the first source of each pair, so reads, the policy store, schemas and principal loading are unchanged.
  - **Maintenance** (`interlaken-exec`, `closure.rs`): each closure in a plan carries its mirrors, written with every flush; an edges table of any source plans maintenance; `guard_dml` refuses DML on every source's closure table. `count_edges` adds or takes away a source's edges as inserting or deleting them would, and `copy_closure` fills a new source's (empty) closure table from the first's.
  - **Declaring** another source: one per namespace (the edges'), refused otherwise as `already exists`; its closure table must be empty; the engine copies the closure. Any source declared over existing edges, first or not, has them counted, so a membership dropped and declared again starts right.
  - **Dropping:** `Session::drop_membership` drops the only source, or of several, the search path's first namespace's, or else the one the principal owns; it needs the owner of that source's namespace. Its edges are taken out of every closure first, composed ones included, and with other sources left its own closure table, which mirrored theirs, is emptied. Dropping the first source makes the next one's closure the one read. Dropping a namespace takes its sources' edges out the same way, while everything they compose with is still declared.
  - **Dumps** declare every source.
  - **Changed for every membership:** dropping one used to leave its paths in its closure and in composed ones. Now they go with it.
  - **Tests** (`tests/membership_sources.rs`): two sources combining, existing edges counted at declaration, closures alike, one per namespace, the owner dropping its own and not another's, the search path choosing, the first source dropped with the next read, a new source starting from a copy, a namespace drop taking its edges away, and an only source dropped and declared again.
- [ ] **Phase 4: Revoking** - Revocation as a proposal in the granted set.

## Consequences

### Positive

- **Namespaces are modules, not boundaries.** One namespace can extend access to another's data when the data's owner allows it, and only then.
- **Who granted what is recorded,** by the identity that applied it, not by which namespace happens to hold the policy.
- **Owners keep the last word:** their forbids bind every other set.
- **Several namespaces can build on the same types** with memberships of their own, with no first-come advantage.

### Negative

- **Decisions read more sets.** A type's provider combines every contributing set, so a change anywhere can invalidate several caches.
- **Validation needs the principal** applying each change. Embedders that apply everything as one service lose the point of it (Terbo ADR-0038 passes the installer's identity).
- **Memberships from several sources** make closures larger and composition more expensive.
- **Grant policies are a second policy language to get right.** A wrong grant policy opens a type to every namespace whose owner holds the role.

## Alternatives considered

- **Keeping confinement** and having owners write the other namespace's permits for it. The data's owner would have to know every consumer, which is the opposite of how modules compose.
- **Unconfined sets with no grant check** (ADR-0042's own rejected alternative). Any owner could grant itself everything.
- **Grants as a table of (namespace, type, actions)** rather than Cedar. Simpler, but couldn't say "anyone holding this role", or limit by action or kind.

## Open Questions

- **Conditions:** should reading another type's attributes in a condition need a weaker right than granting access (a separate `reference` action)?
- **Grandfathering:** should withdrawing the right to grant flag the grants it made for review, rather than leaving them silently?

## References

- ADR-0017 (entities and hierarchy closures), ADR-0018 (write checks), ADR-0020 (Cedar), ADR-0030 (policy proposals), ADR-0031 (catalog), ADR-0042 (namespaces and scoped policies)
- Terbo ADR-0030 (shared data Apps), Terbo ADR-0035 (the Platform's customers), Terbo ADR-0038 (granting across Apps)
