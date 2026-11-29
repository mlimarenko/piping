# Changelog

## 1.0.2

### Added

- Topbar search groups accessible inventory, access-control, integration,
  automation and monitoring records with portal pages and settings. Results
  respect read permissions and do not search secret values.
- Save inventory filters and bookmarks, export selected or filtered records,
  and preview bulk changes and imports.
- Explore rack elevations, power capacity, circuit traces, physical topology,
  BGP sessions and DNS records. Configuration contexts support profiles and
  rendered templates.
- Review object activity, responsibilities, subscriptions and notifications.
  Remote inventory data sources show revision status.
- Connections support SSH jump hosts and OpenSSH options. VNC and RDP sessions
  offer display scaling and per-host quality settings. Playbook history records
  the launch source.
- Inventory synchronization and playbooks can run under service principals with
  explicit grants.
- Monitoring rules select profiles using inventory criteria, with host and target
  previews, zero-match confirmation and assignment lineage. External target
  groups and access profiles extend collector configuration.
- Explore dataflow topology with URL-backed views and inspect resolved endpoints.
  Zabbix integration includes metrics and host provisioning.
- Release backend images can send sanitized internal API error reports to a
  configured GlitchTip or Sentry HTTPS DSN. Without a DSN, no reports are sent.
  `PIPING_ERROR_REPORTING_ENABLED=false` disables reporting separately.

### Changed

- `GET /api/v1/search` adds grouped search to the OpenAPI contract. Regenerate
  typed clients from the release schema and review integrations before upgrading.
- The OpenAPI contract no longer lists
  `GET /api/v1/providers/{id}/registry/resources` or
  `GET /api/v1/providers/{id}/registry/resources/{resource_key}`. The provider
  `source-catalogue` endpoints have a different response contract and are not
  drop-in replacements.
- Connections targets and affected inventory lists use the JSON `ordering`
  query parameter instead of `sort` and `order`.
- Session creation and resumption return a `websocket_url` without `proxy.token`
  or `proxy.token_ttl_seconds`; the API owns the upstream proxy credential.
  Clients with exhaustive access-control enums should handle `SERVICE_PRINCIPAL`.

### Fixed

- NetBox synchronization reports run coverage and conflicts. An incomplete
  source snapshot does not establish that unobserved objects or selectors were
  deleted.

### Installation and upgrades

Existing installations are managed with Docker Compose; rerunning the fresh
installer is not an upgrade. Preserve the Compose project, profiles, ports,
configuration, secrets, certificates and volumes. Update only the application
services with images from one release; do not change the PostgreSQL provider or
major version as part of the application update.

Public upgrades from 1.0.0 keep the published SQLx history and apply one new
migration. Do not switch an installation using internal RC migrations to the
public image on the same database.

This release contains database migrations. Stop application services, ingress
and external writers; keep the previous image references and configuration;
and verify a database backup by restoring it into an isolated database on the
same PostgreSQL version. Follow the
[migration and recovery instructions](README.md#release-with-database-migrations)
before starting the updated application. Do not use `down -v`.

## 1.0.1

### Added

- Topbar search groups accessible inventory, access-control, integration,
  automation and monitoring records with portal pages and settings. Results
  respect read permissions and do not search secret values.
- Save inventory filters and bookmarks, export selected or filtered records,
  and preview bulk changes and imports.
- Explore rack elevations, power capacity, circuit traces, physical topology,
  BGP sessions and DNS records. Configuration contexts support profiles and
  rendered templates.
- Review object activity, responsibilities, subscriptions and notifications.
  Remote inventory data sources show revision status.
- Connections support SSH jump hosts and OpenSSH options. VNC and RDP sessions
  offer display scaling and per-host quality settings. Playbook history records
  the launch source.
- Inventory synchronization and playbooks can run under service principals with
  explicit grants.
- Monitoring rules select profiles using inventory criteria, with host and target
  previews, zero-match confirmation and assignment lineage. External target
  groups and access profiles extend collector configuration.
- Explore dataflow topology with URL-backed views and inspect resolved endpoints.
  Zabbix integration includes metrics and host provisioning.
- Release backend images can send sanitized internal API error reports to a
  configured GlitchTip or Sentry HTTPS DSN. Without a DSN, no reports are sent.
  `PIPING_ERROR_REPORTING_ENABLED=false` disables reporting separately.

### Changed

- `GET /api/v1/search` adds grouped search to the OpenAPI contract. Regenerate
  typed clients from the release schema and review integrations before upgrading.
- The OpenAPI contract no longer lists
  `GET /api/v1/providers/{id}/registry/resources` or
  `GET /api/v1/providers/{id}/registry/resources/{resource_key}`. The provider
  `source-catalogue` endpoints have a different response contract and are not
  drop-in replacements.
- Connections targets and affected inventory lists use the JSON `ordering`
  query parameter instead of `sort` and `order`.
- Session creation and resumption return a `websocket_url` without `proxy.token`
  or `proxy.token_ttl_seconds`; the API owns the upstream proxy credential.
  Clients with exhaustive access-control enums should handle `SERVICE_PRINCIPAL`.

### Fixed

- NetBox synchronization reports run coverage and conflicts. An incomplete
  source snapshot does not establish that unobserved objects or selectors were
  deleted.

### Installation and upgrades

Existing installations are managed with Docker Compose; rerunning the fresh
installer is not an upgrade. Preserve the Compose project, profiles, ports,
configuration, secrets, certificates and volumes. Update only the application
services with images from one release; do not change the PostgreSQL provider or
major version as part of the application update.

Public upgrades from 1.0.0 keep the published SQLx history and apply one new
migration. Do not switch an installation using internal RC migrations to the
public image on the same database.

This release contains database migrations. Stop application services, ingress
and external writers; keep the previous image references and configuration;
and verify a database backup by restoring it into an isolated database on the
same PostgreSQL version. Follow the
[migration and recovery instructions](README.md#release-with-database-migrations)
before starting the updated application. Do not use `down -v`.

## 1.0.0

### Added

- Infrastructure inventory for devices, virtual machines, sites and IP addresses.
- Browser-based SSH, RDP and VNC sessions with role and policy controls.
- Ansible playbook execution against inventory targets, NetBox synchronization
  and Prometheus-compatible service discovery.
- Scoped MCP and API access, including explicitly permitted SSH actions with
  the configured infrastructure identity and audit log.
- A self-hosted installer and public container images.

### Installation and upgrades

The installer requires Linux/amd64 and Docker Compose. The initial self-signed
certificate needs browser trust. Preserve the installation's private `.env`
file and data: rerunning the installer cannot recover lost secrets and does not
automatically upgrade images. Explicit updates use the guarded backup and
migration flow. Existing plaintext FHRP keys require the documented preparation
and recovery procedure, not ordinary startup.
