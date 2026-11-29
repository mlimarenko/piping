# Zabbix 7+ host provisioning

Monitoring owns the binding between a Piping inventory object (device or VM) and
a Zabbix host. Provisioning is not a NetBox provider: the inventory tables stay
the only write path and Zabbix is a monitoring consumer.

## Contract

- Unit of control is `(kind, inventory UUID)`, never a connection session.
  `device` and `virtual_machine` use the canonical `dcim_device` /
  `virtualization_virtualmachine` UUIDs.
- `monitoring_host_binding` stores the source, local object, ownership token,
  Zabbix hostid, applied revision/hash, managed child ids, reconcile state and a
  safe error. Rows are retained when the object is deleted.
- `monitoring_provisioning_policy` is a sparse typed overlay. Scopes are
  `global < tenant < site < role < device|virtual_machine`. Scalar fields use the
  most specific value; `groups`/`templates` apply explicit add/remove; tags,
  macros and inventory fields merge per key with explicit removals.
  `collector` is one atomic choice: `{"kind":"server"}`,
  `{"kind":"proxy","proxy":"<id>"}` or
  `{"kind":"proxy_group","proxy_group":"<id>"}`. The most specific policy
  replaces the broader collector; mixed or legacy `server`/`proxy`/`proxy_group`
  fields are rejected before persistence.
  SNMP v1/v2 communities are named secrets (`community_secret_ref`) or a
  non-secret Zabbix macro reference (`community_macro_ref`, for example
  `{$SNMP_COMMUNITY}`); literal community text is rejected.
- Read and write credentials are separate named-secret usage bindings on the
  same query source: `bearer_token` for reads, `writer_token` for writes.
  Only MONITORING Update may bind the writer or activate a policy.
  Using a named secret also requires its per-secret `Secret` permission; protected
  secrets cannot be bound or exported through policies. The same checks apply to
  immediate catalog, preview and adoption requests.
- Zabbix 7.0 or newer is required. JSON-RPC uses Bearer authentication only;
  `auth_mode` other than `bearer` is rejected. Host identity is the persistent
  hostid; managed reads must not fall back to a name when a binding exists.
- Ownership markers are reserved host tags: `piping.managed`, `piping.owner`,
  `piping.object`, `piping.binding`. A host with the same name but no matching
  marker is a conflict, never an implicit adoption.
  Ownership requires the installation, inventory object and binding together.
  Explicit adoption accepts only hosts without reserved Piping tags; an already
  managed host must be reconciled through its existing binding. A matching object
  UUID alone does not authorize adopting a host from another installation.

## Reconciliation

A binding is born from one canonical discovery sweep over the inventory/policy
join, not from a name match. Inventory insert/update/delete, policy changes,
source changes and writer activation mark one `monitoring_provisioning_sweep`
row dirty in the same transaction; the worker claims the sweep before claiming
reconcile work. Native inventory saves therefore never call Zabbix. Activation
binds existing matching objects, and a later inventory insert binds its first
object on the next tick. Objects with no enabled, writer-enabled matching policy
get no binding.

Inventory update/delete, primary address changes, role/site/tenant
changes and writer-credential changes enqueue existing bindings through
migration `0040` triggers; migration `0041` adds the durable discovery marker.
This covers REST, bulk, MCP and NetBox import because they share those tables.

The worker claims bounded work with a lease and fences the binding revision.
It resolves the desired host, reads the real Zabbix host, applies point
operations and verifies ownership before recording the applied revision.

- Groups/templates use `host.massadd`/`host.massremove`. Only ids previously
  managed by Piping are removed; foreign ids survive. Template removal defaults
  to `keep`; `clear` is destructive and must be selected explicitly.
- Interfaces and user macros use point methods. Tags preserve foreign names;
  inventory fields preserve foreign values.
- A lost `host.create` response is `uncertain`: the next pass searches the
  ownership marker before retrying, so a retry cannot create a duplicate.
- Deleting an inventory object enqueues retirement. Retirement disables the
  owned host and preserves its history; it never deletes the host by default.
  Pausing a binding cancels pending work and stops writes.

## Typed policy contract

`PolicySpec` and its nested schema types are the public REST contract:
`CollectionSpec`, `TagSpec`, `MacroSpec`, `SnmpSpec`, `InterfaceSpec`,
`InventorySpec`, `TlsSpec`, `CollectorChoice`. The policy
`collector` is one tagged object (`kind`: `server`, `proxy` or `proxy_group`).
SNMP v1/v2 uses `community_macro_ref` (a `{$MACRO}` reference) or
`community_secret_ref`; literal community text is not part of the contract.

## REST

All routes are under `/api/v1/monitoring/zabbix/provisioning`.

| method | path | purpose |
| --- | --- | --- |
| GET/POST | `/policies` | list / create typed policies |
| PUT/DELETE | `/policies/{id}` | update / delete |
| POST | `/policies/{id}/activate` | enable writes after a preview at the same revision |
| GET/PUT | `/sources/{id}/writer-credential` | read / bind or clear the writer credential |
| GET | `/sources/{id}/catalog` | cached groups, templates, proxies, proxy groups, version |
| POST | `/sources/{id}/catalog/refresh` | fetch and cache the remote catalog |
| GET | `/sources/{id}/preview` | desired state, diff, conflicts and activation blockers for one object |
| GET | `/bindings` | managed bindings and their state |
| POST | `/bindings/adopt` | explicit adoption of an existing hostid |
| POST | `/bindings/{id}/{action}` | `reconcile`, `pause`, `resume` or `retire` |
| GET | `/journal` | safe action journal |
| GET | `/summary` | state counts and due work |

`POST /api/v1/monitoring/metric-queries/zabbix-items` returns at most 100
host-scoped items (`itemid`, `name`, `key`, `units`, `value_type`) with
`has_more`; search matches item names and keys and never returns current values.
