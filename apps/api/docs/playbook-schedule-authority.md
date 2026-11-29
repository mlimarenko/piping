# Playbook launch and schedule authority

A manual launch uses the authenticated user unless the request names a
`service_principal_id`. A schedule stores exactly one owner: `owner_user_id`
or `service_principal_id`. Without an explicit service principal, the
authenticated user becomes the owner. A schedule update cannot change its
owner, and a user-owned schedule can only be updated by that user.

Selecting a service principal for a launch or schedule, or editing its
schedule, requires `Execute` on `service_principal:<id>` in addition to the
normal request permissions. The service principal must be an active,
unrevoked playbook principal. A personal API token cannot delegate execution
to a service principal. Its scope ceiling still applies to user requests.

Saving, firing and dispatching check the execution principal against the
prepared launch using current policy. For a service principal this means its
own policy, not the request user's. A schedule fire does not reuse the
creator's request or token. The request initiator remains the actor of the
manual launch admission event, with the selected service principal as the
delegated principal. Worker lifecycle events use the run group's stored
execution identity.

## Supported service-principal launches

Native inventory uses the supervisor's group callback token for events,
console and completion. That token reports on the dispatch; it does not
grant inventory access. To use a shared Piping SSH record, grant
`DelegateCredentials` on each record in the route. Personal records are
not available to service principals.

Managed inventory additionally needs `Read` on the target set and `Connect`
and `DelegateCredentials` on each target. Assign one SSH transport. Grant
`DelegateCredentials` on its shared account, applied defaults, their template
bases and each referenced jump record. A credential needs both the exact
`connection_config:record` field binding and the principal's own
`service_principal:credential` binding, plus `Execute` on that secret.
Target-only bindings and personal credentials cannot supply these fields.
The worker checks the prepared route, its records and these grants again when
it reads the value. SSH host-key pins are required in both modes.

A managed run's sandbox token can read the firewall policy of its bound host or
submit a discovery report for that host. The owner must still be able to read
the relevant inventory and targets; discovery also requires `Create` and
`Update` on Monitoring. The token cannot list or mutate generic inventory.

Runtime environment secrets must still match the template's usage binding
and be unprotected. Export requires both `DelegateCredentials` and `Execute`
on the secret. A service principal also needs a live
`service_principal:credential` binding owned by that exact principal and
pointing to that exact secret. The worker reads current policy, bindings and
the encrypted value in one database snapshot at resolution. A removed binding
or revoked grant refuses the next resolution. The launch snapshot records
secret references, not values or policy grants.

## Paused schedules

A scheduled fire refused with `Forbidden` stops the schedule. The scheduler
records `owner_access_revoked` and emits
`playbook.schedule.owner_access_revoked`. Transient storage errors retain
their existing retry behavior.

`0021_playbook_schedule_owner.sql` archived the previous principal in
`migrated_from_service_principal_id` and paused schedules whose user owner
was missing or inactive. The pause metadata records why the row was paused,
not its earlier `enabled` value. `0069_service_principal.sql` permits explicit
service-principal ownership; it does not use that archived ID to select an
owner. Confirm the current owner before enabling a paused schedule. If the
owner must change, create a replacement schedule with the intended owner and
keep the previous schedule disabled.

## Native jobs triggered by inventory events

Create a `native_job` rule with `action_config` containing exactly
`job_template_id` and `service_principal_id`. A new rule is inactive unless the
request explicitly sets `enabled: true`. To activate or reauthorize an existing
rule, PATCH `/api/v1/event-rules/{id}/native-job` with `expected_revision`,
`enabled: true` and the two IDs in `action_config`. To deactivate it, send
`enabled: false` and omit `action_config`. Activation never replays earlier events
or deliveries, including pending rows preserved by `0070`.

Configuration requires Inventory `Update` and `Execute` in addition to the
creation guard, `Execute` on the exact playbook principal, and `Execute` plus
`ExecuteNative` on the template. A personal API token cannot delegate execution
to the principal. At delivery, the rule author must still be active and hold
those grants; both the author and the playbook principal must be able to read
the event image and any current row. Device and VM events also require
`ConnectionTarget` Read. If the policy depends on a host's historical region,
the event stays hidden because that region is not recorded. The principal
needs its own template and launch grants.

Only freshly captured writes made with a user identity in the native inventory
transaction are eligible. Unattributed, sync, restore and playbook-token writes
are inspectable subject to ordinary object visibility but do not trigger native
jobs. Conditions see only the allowed scalar fields of the event; the run uses the
template's configured inputs, not event values. Webhook execution is unchanged.

The delivery, run group, and enqueue audit commit together. A delivered row
means the group was queued, not that the playbook succeeded. Cancel a queued delivery
before handoff; afterward, use the playbook run-group controls. A failed native
delivery can be retried only while its rule revision is still active and the
delivery has attempts left. A retry cannot reauthorize a historical delivery.
