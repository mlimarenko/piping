# Public database migrations

Piping.App 1.0.1 keeps the 28 migrations published in 1.0.0 unchanged. A
single new SQLx migration, `0029_release_1_0_1.sql`, upgrades a public 1.0.0
database. Fresh installations apply the same files in order.

For an upgrade, follow [Release with database migrations](../../../README.md#release-with-database-migrations).
Stop writers and verify a private backup by restoring it before running the
migration. Keep the previous application's images and configuration with the
backup. If migration fails, inspect the cause while writes are stopped. Do not
edit `_sqlx_migrations` or start the old application on a changed database.

The migration refuses ambiguous or missing Site ASN links and unresolved
policy or audit identities. Resolve those issues and rehearse the upgrade on
the restored copy first. Existing Zabbix alert sources are disabled until an
administrator selects the metric source used to identify hosts and re-enables
them. Their configuration and credentials are retained.

Internal release candidates have a different SQLx history. Do not use the
public image to replace an internal RC on the same database.

## Existing installations: explicit offline transition

A pre-1.0 database needs the [1.0.0 offline transition](https://github.com/mlimarenko/piping/blob/1.0.0/apps/api/migrations/README.md#existing-installations-explicit-offline-transition)
before this upgrade. Use the procedure and files from that version; startup
does not rewrite old migration records.

## Legacy FHRP auth keys

For existing plaintext FHRP authentication keys, follow the
[1.0.0 offline conversion procedure](https://github.com/mlimarenko/piping/blob/1.0.0/apps/api/migrations/README.md#fhrp-auth-key-retirement-0004).
Migration and startup do not convert plaintext keys on their own.
