# NetBox source sync

A `pull_only` NetBox source reads from NetBox and writes to the local inventory.
It does not provision webhooks or send outbound updates, even when a queued
event is replayed. Those operations require `bidirectional` sync. Each pull
resolves the provider's API token from its secret binding. Before committing,
it rechecks the credential revision, provider state and pinned mapping.

## What one pull observes

A pull traverses the complete compiled catalogue of the target, not a subset. The
collector refuses a page whose count drifts, a repeated cursor, a duplicate
identity or an incomplete response, and it only issues completed-manifest
evidence when every collection reached a terminal page — an observed empty
collection is different from an omitted one. That evidence is bound to the
provider, the immutable mapping version and the exact record digest.

An optional namespace (the Data Flows plugin) is discovered from the live schema.
When the plugin is not exposed, its collections are withheld rather than observed
empty: the core catalogue still pulls, the mapping needs no optional entities, and
a previously imported plugin keeps its rows while the capability is unavailable.
A plugin that is present must be fully traversed and fully mapped; a schema or
permission failure fails the pull instead of silently dropping its entities.

**Last full read for this mapping version** shows when a run finished reading
all collections in its manifest. Open that run from the source overview or from
another run's details. A later partial or failed pull does not advance this
timestamp. The receipt describes what the NetBox token could see then; it does
not establish what the current endpoint or token can see now.

## Absence and deletion

Missing from a collection means **not observed**. Even a successful traversal
cannot tell whether a record was deleted in NetBox or hidden by an external
permission or filter change. Repeating the traversal under the same local
configuration does not resolve that uncertainty. The pull retains the native
record, its binding and the units it owns, clears any old absence counters for
those units, and reports `source_record_not_observed`. If the record returns,
the pull can update the existing binding.

For a **present** record, two consecutive completed pulls in the same configured
source generation must observe the mapped field excluding the same proved unit.
The first exclusion is pending; the second confirms it. An expression that
reads no source field, or reads a missing field, does not count, even if it
computes an empty list. Such a pull clears the earlier exclusion. Seeing the
unit again or changing the configured generation also clears the count. These
checks do not establish that a returned list contains every member.

Only under the mapping's `delete_source_owned` policy may a unit confirmed by
this path be removed. Removal additionally requires the unit to be source-created:
the writer mints a proof only when it observed the native row absent and created
it in the same transaction, and stores a digest of the persisted state. A local
edit, a delete-and-recreate, a conflicting owner or a proof whose native
generation moved relinquishes eligibility permanently — a later pull cannot
re-adopt it by value equality. Rows that predate the proof, including every row
of the sealed transfer path, stay unproven and are never deleted.

The native side keeps its own budget: every inbound effect is read from
PostgreSQL's catalog, a retained child under any action (including `CASCADE` and
`SET NULL`) blocks the removal, composite keys are counted and blocked instead of
being given an invented identity, and the complete set is deleted children-first
in one savepoint with deferred checks after the whole set. Derived trees, device
and virtual-machine counters and prefix bookkeeping are recomputed for the
removals as they already are for upserts.

Any conflict rolls back the entire pull — inventory rows, bindings, proofs,
absence counters and job completion — and the sanitized reconciliation report is
written afterwards so the failure stays visible. Under `retain_and_report`, the
job reports pending and confirmed absences and applies no absence-driven removal.

## Operating notes

* A mapping's absence policy is immutable per version; changing it creates a new
  version, which resets the source generation and therefore the confirmation
  count.
* New pull schedules use the source's service principal. Existing user and PAT
  schedules keep their stored identity. A fire is skipped while the source
  domain's lease is held; a revoked principal cannot commit a partial pull.
* Leave the webhook body template empty in NetBox 4.7.1. Piping verifies the
  signature on the original body and reads the qualified `object_type` (for
  example, `dcim.site`). If NetBox supplies `request.id`, it identifies the
  originating request, not the actor. Custom bodies using top-level `model`
  or `request_id` are not accepted.
* Deleting a source transport locally leaves its webhook and event rule in the
  original NetBox instance, including objects left by a partial bootstrap.
  Before manual cleanup, verify the original instance, each object's association
  with your source UUID, and the configured callback. A matching name or numeric
   ID alone does not establish ownership.

## Discrepancy links from inventory

An inventory card links to an unresolved live discrepancy only when the first
hold recorded its transport and observed binding. The transport must still be
enabled, and the binding and its live revision must still match. Replacing a
transport in the same domain does not reassign the recorded discrepancy.

`GET /api/v1/sync/conflicts/object-link` takes the native `object_type` and
`object_id`. It returns `provider_id` and `conflict_id` only if the requester
can read the object, the recorded source and the provider collection, including
under a personal token's scopes. A `404` means the endpoint cannot provide an
address, not that the object has no conflicts.

## Source principal access

`GET /api/v1/providers/{id}/service-principal` shows the attached identity and
its status, including when the transport is paused. A session needs `Read` on
both `inventory:source:<provider UUID>` and `service_principal:<principal UUID>`.
Access to the playbook principals list does not grant access to this route.
The response does not contain credentials.

Use `PATCH /api/v1/providers/{id}/service-principal` with
`{"status":"disabled"}` to pause the identity and `{"status":"active"}` to
resume it. This requires `Update` on both resources above. `{"status":"revoked"}`
permanently revokes the identity. These commands do not change the transport
or its grants.

New sources get the `inventory-source-default:<domain UUID>` policy for their
own domain. Use the existing policy editor to narrow or override the grant
explicitly. Reattaching a source does not recreate or enable its policy.

For release images and offline installation updates, see
[Update](../../../README.md#update). Managed-installation operations: OPS-A-85.
