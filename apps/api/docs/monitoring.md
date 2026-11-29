# External host metrics

The metric-read path does not copy a time-series database or change the
monitoring server's configuration. Prometheus-compatible sources and Zabbix share
metric definitions, sets, inventory assignments and display descriptors.

## Configure in the interface

1. Create a query source, select Zabbix and enter its JSON-RPC endpoint. Select
   a named API-token secret; do not paste a token into the URL.
2. Select how inventory objects match Zabbix hosts and how long samples remain
   current. Assign the source to the intended tenant, site, role or object.
3. Create a Zabbix metric. Select a source and target, then search the target's
   item names or keys. Selecting an item inserts its reusable key; a shared
   metric definition can use that key on other hosts.
4. Run the live test, check its source, target and formatted preview, then set
   the display and thresholds. Add the definition to the intended metric set
   and inventory assignments.

The source editor exposes mapping, freshness, group restrictions and internal
test-address permissions as form fields. No JSON editor is required. A fixed
Zabbix host ID belongs on a source assigned only to the intended object.

## Source and metric assignment

A query source defines the endpoint, named-secret binding, timeout and provider
options. Credentials belong to the named secret, never to the URL or `options`.
Use a read-only Zabbix API token whose account can access the required hosts and
the `host.get`, `item.get` and `history.get` methods.

Source assignments select one effective source per provider type for each
inventory object. Precedence, from lowest to highest, is global, tenant, site,
role, then the individual device, virtual machine or connection target. Within
one precedence level, higher assignment weight wins; assignment ID breaks ties.
Use site or tenant assignments to select different Zabbix installations without
duplicating metric definitions.

Metric sets select reusable metric definitions. Profiles and their inventory
assignments apply those definitions to the intended objects. Display settings
such as the label, unit, thresholds, list presentation and inspector visibility
remain part of the existing metric contract.

## Zabbix options

Set `source_type` to `zabbix` and `query_url` to the complete JSON-RPC endpoint,
for example `https://zabbix.example/api_jsonrpc.php`.

| Option | Meaning |
| --- | --- |
| `auth_mode` | `bearer`; Zabbix 7.0+ tokens are sent in the Authorization header, never in JSON-RPC request bodies |
| `host_match` | `host_name` by default, `host_address` for an interface IP, or `host_id` for the Piping object ID |
| `zabbix_host` | Host selector template; `$host`, `$host_name`, `$host_address` and `$host_id` use the current Piping object's identity |
| `zabbix_hostid` | Explicit Zabbix host ID or template; use a static ID only on a source assigned to the intended individual object |
| `zabbix_groupids` | Optional array of Zabbix host-group ID strings that restricts host lookup |
| `monitored_only` | `true` by default; restricts item lookup to enabled items on monitored hosts |
| `max_age_seconds` | Maximum age of a current sample, default `300`; accepts an integer from `30` to `86400` |

For name matching, an exact technical host name takes precedence over an exact
visible name. A missing or ambiguous match is an error, not permission to pick
the first result. Address matching uses Zabbix interface IPs.

The same host resolver is used for current values, history and list polling.
An item ID must still belong to the resolved host. An item-name search must
produce a unique item; use the exact item key or item ID when names overlap.

For [Piping-managed Zabbix hosts](zabbix-provisioning.md), the source-specific
persisted hostid takes precedence over name, address and template matching.
Pending or retired bindings return an error without falling back to a name.

## Metric selectors and current values

| `query_type` | `query` |
| --- | --- |
| `zabbix_item_key` | Exact item key; the default selector for Zabbix |
| `zabbix_item_name` | Item-name search that must resolve to one item |
| `zabbix_itemid` | Item ID, additionally restricted to the resolved host |

Numeric metrics use finite numeric item values. Explicit `text` and `log`
definitions retain textual values within the payload bound. Unsupported items,
missing samples, future timestamps and samples at least `max_age_seconds` old do
not become zero or a newly refreshed value. Current-value freshness does not
prevent reading an item's historical samples.

`POST /api/v1/monitoring/metric-queries/test` accepts `query_type`,
`value_type` and `query_source_id` so a test uses the same selector, value
interpretation and exact source as the metric being configured. An explicitly
selected source must be assigned to the target and match the provider and URL.
Zabbix tests require a `target_id`. Bound source credentials
remain subject to the existing named-secret and target/configuration policies.

`POST /api/v1/monitoring/metric-queries/zabbix-items` lists items for a selected
source and target under those same policy and network boundaries. It searches
item names and keys, returns at most 100 entries and marks additional results
with `has_more`. It does not return current values or credentials.

Latest-value requests can select stored definitions with repeated
`metric_query_id` parameters; history requests accept one `metric_query_id`
alongside its query text. IDs are resolved only among the target's configured
definitions. Text-only selection must be unambiguous. Two providers or Zabbix
selector types may use the same query text without sharing values, sparkline
samples or history-cache entries.

## List polling and search

The background poller reads Zabbix hosts in batches of at most 100, reuses the
effective source assignments and retains the existing limits of 5000 hosts and
64 metric descriptors per host. Zabbix host templates are resolved inside the
batch rather than being treated as PromQL fleet templates.

Successful results populate the shared per-host Redis cache and, for devices
and virtual machines, the latest-scalar search projection. Scalar expiry uses
the sample's timestamp and source freshness limit, not the time the poller
received it. The existing generation guard prevents an old tick from writing
results after configuration changes.

A source transport failure does not refresh cached samples or search rows.
An authoritative missing or invalid host/item result clears that metric's
projection. One failing source does not stop other sources or alert polling.

### Ping availability in Connections

To use existing ICMP probes for the availability dot, set
`PIPING_MONITORING__LIST_PING_MAX_AGE_SECONDS` on the backend and select
**Availability only** in the instance's Connections monitoring settings.
The age limit is 1–300 seconds; without this variable the availability
selection is unchanged.

Each host needs an assigned Prometheus-compatible query source that correlates
by host UUID and already collects `ping_loss_ratio` as a fraction from 0 to 1.
The list poller reads those samples once per assigned source per tick,
without using slots in the ordinary metric window or sending pings.
The newest sample sets the color: any reply is green, complete loss is red,
and no fresh sample is gray when **Show no data** is enabled. If multiple
probes have the same newest timestamp, a reply wins. Expiry is measured from
that timestamp, not from cache refresh. There is no fallback to scrape health
(`up`). Metric sets, host details and alerts do not change.

## Service targets (candidate)

The service-target contract below belongs to the service-targets candidate and
is not yet released for customer use.

A discovered `service` is a monitoring target in its own right. The discovery
query used by `/api/v1/monitoring/sd`, `/sd/preview` and `/coverage` accepts
`kind=service`; `all`, which is also the default, includes every targetable kind.
The query value is normalized before comparison, so ` Service ` is accepted,
while `services`, `svc` and `ipam.service` are rejected with a validation error
instead of being mapped to a host kind. Target rules use exact canonical values:
`device`, `virtual_machine` and `service` are accepted, and `services`, `Service`
and `svc` are rejected. A `service` match selects service rows only, never a
device or virtual machine that carries a service role.

A service row keeps its own inventory id as `host_id`. A `service` profile
assignment binds that same id at object precedence, because the object scope
requires the row's own kind and id; a `device` or `virtual_machine` scope does
not match the service declared on that host. Site, tenant and role scopes reach
the service through the facets it inherits from its parent, not through the
parent's object id.

The parent is the object the service is declared on: a device, a virtual machine
or an FHRP group. The parent must still exist and carry one of those canonical
types; a dangling reference produces no service row. The address is
deterministic: the first bound service IP in `(address, binding id)` order, then
the parent's `primary_ip4`, then `primary_ip6`. An FHRP group supplies no
address. A service with no usable address keeps an empty address and remains in
the candidate scan; an enabled assignment renders no target and coverage reports
`no_target`.

The metrics port is the one an effective assignment declares: the profile item's
`port`, else the exporter's `default_port`. A service never takes the request
`port`, the configured `sd_default_port` or a listener port mapping, and
`with_port` neither adds nor removes it. When at least one assignment is enabled
and no effective assignment declares a port, the service renders no target and
is reported as `no_metrics_port`; an assignment that declares a port is not
blocked by the port precondition. A service with no matching assignment keeps
`no_assignment`, one whose matching assignments are all disabled keeps
`disabled_assignment`, and a status exclusion outranks the service reasons.

Target source `address` uses the resolved address and `id` uses the service's
own id. `name` uses the parent name only for a device or virtual-machine parent:
the service's own name is a service label and an FHRP group has no host name, so
neither is turned into a DNS target.

Service targets carry both identities in their labels. `piping_target_id` and
`piping_service_id` are the service id and `piping_target_kind` is `service`.
`piping_service_parent_id`, `piping_service_parent_kind` and
`piping_service_parent_name` describe the parent; the name is the parent's
catalog display name, and for an FHRP group that is the group label, not a DNS
name. `piping_service_address_source` is `service_ipaddress` or
`parent_address`, and `piping_service_port_source` is `assignment` whenever a
port was published. A service row never sets `piping_host_id`, which remains the
correlation key for host-owned series; `piping_host_name` and
`piping_host_address` describe the target row, and site, tenant and role labels
and ids are the parent's inherited facets.

Row visibility for a service needs two independent legs: the service object
(`Read × Inventory` for `ipam.service`) and the parent's own projection. A device
or virtual-machine parent keeps the association-reference mask - its typed
Inventory projection with the connection-target leg; an `ipam.fhrpgroup` parent
has no site, tenant, role or status of its own and is decided by its coarse typed
projection. The predicate is part of the SQL `WHERE` clause before
`LIMIT`/`OFFSET`, so a hidden row cannot consume a page slot or be counted. The
preview `total` is the size of the resolved eligible fleet within the scan limit,
and `offset` and `limit` select from that set.

A service declared on an FHRP group has no device status and no site, so the
default device- and site-status allowlists from the SD label settings do not
exclude it. Explicit `status` and `site_status` filters remain strict and still
exclude it, because the row has no matching status.

`GET /api/v1/monitoring/sd` is the machine feed: the configured SD token
authenticates it, it applies no caller row visibility and returns the whole
fleet, services included; it rejects `limit` and `offset`. The human
`/sd/preview` and `/coverage` endpoints keep their existing gates and are scoped
to the caller's visible rows, so a caller without the required grants sees no
service merely because the object exists. Coverage publishes `no_metrics_port`
per host and in `reason_totals`.

Device and virtual-machine behavior is unchanged, including the host port
fallback. The background poller, discovery-report ingestion, metric-query host
resolution and per-target observability reads stay host-only (device and virtual
machine); they do not resolve a service row as a host.

## Inventory IP targets

An `ip_address` target refers to one `ipam.ipaddress` record. Select it with an
explicit profile assignment whose `scope_type` is `ip_address` and whose
`scope_id` is the IP record's UUID. Global assignments and target rules do not
select IP records automatically. A disabled explicit assignment retains the
candidate for coverage diagnostics but does not emit a scrape target.

Discovery queries accept `kind=ip_address`; the default `all` set includes
explicitly selected IPs. Host-only monitoring endpoints still accept device and
virtual-machine identities only. A selected IP keeps its own tenant, status,
family and VRF rather than inheriting those facts from a host.

Target source `address` uses the selected record's address without the CIDR
suffix. `name` uses only that record's `dns_name`; an empty name produces no
target. `id` uses the IP record's UUID. Interface and tunnel expansion are not
valid sources for this target kind. No source falls back to a different IP
record, parent hostname or another VRF.

The metrics port comes from the profile item or the exporter's declared
`default_port`. Request `port`, `sd_default_port` and `with_port` do not supply,
replace or remove it. IPv6 targets with a port use bracket notation. A nonempty
assignment `target` must restate the selected record's canonical target, with or
without its declared port; it cannot redirect the scrape under that IP identity.
Coverage reports `no_metrics_port` when no port is declared, and `no_target`
when the selected source cannot produce a valid target.

Targets carry `piping_ip_address_id`, `piping_ip_cidr`, `piping_ip_family`,
`piping_ip_vrf_id`, `piping_ip_vrf` and `piping_ip_port_source=assignment`.
They do not set the host correlation key `piping_host_id`. Equal address strings
in different VRFs remain distinct inventory targets. `SingleGroup` is refused
when IP candidates are present because it would erase that identity.

A parentless IP requires the same explicit assignment. A parented IP must have a
supported, existing assigned object, and discovery requires both the IP read
projection and its owner mask. Unknown or dangling parent references are
excluded. Creating or changing an IP assignment requires Monitoring config
write permission and Inventory read access to the selected IP; it does not
require permission to update the IP record. Missing and unreadable scope
references return the same generic not-found response.
