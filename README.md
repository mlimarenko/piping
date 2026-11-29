# Piping

Self-hosted infrastructure inventory, browser-based remote sessions and Ansible automation.

[piping.space](https://piping.space) · [Install](#install) · [Contribute](CONTRIBUTING.md) · [License](LICENSE)

[Explore Piping](https://piping.space) — a scroll-driven product tour, followed by the [interactive demo](https://piping.space/demo).

Russian-language film. The interface uses synthetic demo data; sessions are simulated.

## Features

- Inventory for devices, virtual machines, sites and IP addresses
- Global search for accessible records, portal pages and settings from the topbar
- [Configuration contexts](apps/api/docs/config-contexts.md) selected by inventory scopes and tags
- Connections Workspace with tree, card, table and map views and a shared inspector
- Browser-based SSH, RDP and VNC sessions with role and policy controls
- [SSH jump hosts, OpenSSH settings and Desktop TCP forwarding](apps/api/docs/ssh-connections.md)
- Ansible playbook runs against inventory targets
- NetBox imports and synchronization
- Prometheus-compatible HTTP service discovery
- MCP and API access with scoped tokens, including explicitly permitted SSH
  actions using the configured infrastructure identity and audit log

## Try the interface

The demo uses the real frontend with synthetic data. [Run it locally](CONTRIBUTING.md#run-the-ui-demo)
without a backend or credentials. Changes reset on reload.

## Install

On Linux amd64 with Bash, Docker Compose v2, OpenSSL and Python 3.12+:

```sh
curl -fsSL https://raw.githubusercontent.com/mlimarenko/piping/1.0.2/install.sh | bash
```

Open **https://localhost**. The installer creates the stack in `~/piping` and prints
the location of the administrator password. The initial certificate is self-signed.
Keep `.env`, the TLS pair and the database volumes. The installer only creates
fresh installations; an existing stack is managed with Compose.

Run `./install.sh --help` for `--install-dir`, hostname, bind and resource options.
Published ports bind to all interfaces by default. Use `--postgres-bind 127.0.0.1`
and `--redis-bind 127.0.0.1` if only local clients should reach them. Bootstrap
requires the local Docker socket and root or passwordless sudo for the two private
runner directories.

## Update

Run these commands in the installation directory. Keep the existing Compose file,
project, profiles, ports, `.env` secrets, TLS and volumes. Keep the stack's `-f`,
`-p`, `--env-file` and `--profile` flags. Fresh installs set `COMPOSE_PROFILES=edge`;
if an older installer enabled nginx without saving that setting, pass
`--profile edge` to every Compose command. Do not use `down -v` or change the
PostgreSQL provider or major version as part of an application update.

Set `SITE_URL` to the address users open: `https://<host>[:<port>]` when nginx is
installed, otherwise the frontend's published `http://...` address.

Set `PIPING_BACKEND_IMAGE`, `PIPING_FRONTEND_IMAGE` and
`PIPING_ANSIBLE_RUNNER_IMAGE` to images from **one release**:

- **Public:** use the `docker.io/pipingspace/piping-backend`,
  `piping-frontend` and `piping-ansible-runner` references from
  `piping-public-release.json`. Use the release digest or version tag, not `latest`.
- **RC:** log in to the private GitLab Registry and use the three `release/`
  repository digest references from that pipeline's `.ci/release/release.json`.

```sh
docker compose pull backend frontend ansible-runner &&
docker compose up -d --no-build --pull never --no-deps --wait \
  backend frontend ansible-runner
```

If the optional `proxy` service from the backend image is running, include it
with the application services when pulling, stopping and starting them.
`--no-deps` keeps PostgreSQL, Redis and nginx untouched. This sequence is for
releases that do not change the database schema.

After the chain succeeds, check readiness through the site:

```sh
curl -fsS --cacert docker/nginx/ssl/fullchain.pem "$SITE_URL/api/v1/ready"
```

Use `--cacert` for the installer's self-signed certificate; omit it for a
trusted certificate chain or direct HTTP.

### Host without registry access

On a machine with registry access, pull the three verified release references
and record their local IDs with `docker image inspect --format '{{.Id}}'`.
Run `docker save -o piping-images.tar BACKEND_ID FRONTEND_ID RUNNER_ID` with
those IDs and copy the archive with `scp`. On the installation host run
`docker load -i piping-images.tar` instead of `pull`. Confirm that each recorded
ID is present and use those IDs as the three image references in `.env`.

### Release with database migrations

Pull or load the images first. Run `docker compose stop backend frontend ansible-runner`
(include `proxy` if running), stop nginx if installed, and stop external writers.
Leave PostgreSQL and Redis running with their existing images and volumes. Take a
private `pg_dump -Fc` and verify it with `pg_restore --exit-on-error` in a separate,
isolated database on the same PostgreSQL version. Keep the previous image refs and
configuration with the backup.

Run the migration before starting the application:

```sh
docker compose run --rm --no-deps --pull never \
  -e PIPING_START_MODE=migrate backend &&
docker compose up -d --no-build --pull never --no-deps --wait \
  backend frontend ansible-runner
```

Only after the chain succeeds, restart the existing ingress (`docker compose
start --wait nginx` if you stopped nginx). Check `$SITE_URL/api/v1/ready` as above
before restarting external writers.

If a migration fails, leave writers stopped. Inspect the failure; don't edit
`_sqlx_migrations`, retry blindly, or point the old backend at the changed
database. Restore the verified backup with the matching previous release before
reopening traffic, or repair forward. Pre-1.0 ledgers require the
[separate SQLx transition](apps/api/migrations/README.md#existing-installations-explicit-offline-transition).
Finish any previously interrupted update with the release that started it before
taking over the stack with Compose.

## Job execution network

Docker jobs have no network by default. If you set `PIPING_ANSIBLE_JOB_NETWORK`,
use a separate network and manage its firewall and access rules yourself. Never
use the Compose control-plane network. The Docker socket is for the supervisor,
not the jobs. Kubernetes settings are unchanged.

If an existing host uses a previously provisioned job network with systemd and
nftables rules, resolve that host configuration before letting Compose recreate
the runner. Piping no longer installs or maintains those rules.

## Offline map archive

The frontend normally serves its shipped archive at `/maps/world.pmtiles`.
Use a vector PMTiles archive with Protomaps Basemap v4 layers compatible with the
bundled style, and preserve its attribution.
To use an instance-owned archive, back up the installation's `compose.yaml`
and add this bind under `services.frontend.volumes`, using an absolute path to
the archive on the Docker host:

```yaml
- type: bind
  source: /absolute/path/to/world.pmtiles
  target: /usr/share/nginx/html/maps/world.pmtiles
  read_only: true
  bind:
    create_host_path: false
```

The source must exist as a regular file readable by frontend UID 101. Verify its
expected SHA-256 before use. `create_host_path: false` makes a missing source
fail container creation instead of falling back to the image asset. Keep the
archive and base Compose configuration in place across frontend image updates.
For replacement, stage and verify a file on the same filesystem, atomically
rename it into place, then explicitly recreate the frontend: an existing bind
retains the previous inode. Verify the served archive after recreation. To roll
back the first adoption, restore the original Compose configuration and retained
frontend image, then recreate the frontend. Do not change the configuration or
archive while an update is in progress.

Legacy plaintext FHRP keys require the explicit
[offline conversion](apps/api/migrations/README.md#legacy-fhrp-auth-keys), not an
ordinary backup or startup.

## Diagnostics

- **Telemetry** goes to `https://otel.piping.space` by default: server traces,
  metrics and logs, plus anonymous UI metrics. Disable it with
  `PIPING_TELEMETRY_ENABLED=false` or set `OTEL_EXPORTER_OTLP_ENDPOINT` to use
  your own collector. A saved browser opt-out still applies.
- **Error reports** are off without a DSN. On release backend images, set
  `PIPING_ERROR_REPORTING_DSN` to your GlitchTip or Sentry HTTPS DSN to receive
  sanitized internal API errors.
  Set `PIPING_ERROR_REPORTING_ENABLED=false` to switch off just error reports.
  In the shipped Compose file, an unset switch follows `PIPING_TELEMETRY_ENABLED`.

Set these in `.env` and recreate `backend` (and `proxy` for telemetry, if used).
For older Compose files, copy the two error-reporting entries from
`backend.environment` in [compose.yaml](compose.yaml) to keep the same defaults.
Reload open browser tabs for UI telemetry changes.

[Development and contributions](CONTRIBUTING.md) · [Desktop client](apps/desktop/README.md) · [License](LICENSE)
