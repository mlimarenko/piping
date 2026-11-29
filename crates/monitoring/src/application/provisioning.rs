//! Zabbix 7+ provisioning orchestration: durable bindings, policy resolution,
//! preview, adoption, reconciliation and journal.
//!
//! Inventory writes are the only change source: SQL triggers in migration 0040
//! enqueue work in the same transaction, so bulk, REST, MCP and NetBox imports
//! share one invalidation path. This module claims one binding at a time with a
//! lease, fences the desired revision, calls the write provider, verifies the
//! result and only then records the applied revision. A binding with an
//! unresolved create is recovered by its ownership marker before any retry.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::secrets::application::SecretStore;

use super::super::domain::provisioning::{
    DesiredZabbixHost, InventoryFacts, PolicyLayer, PolicySpec, TagSpec, desired_hash,
    resolve_desired_host, validate_policy_spec,
};
use super::super::domain::source::{LatestMetricSourceInfo, ResolvedMetricQuerySource};
use super::super::infrastructure::zabbix_provisioning::{
    Ownership, RemoteHost, RemoteMacro, ResolvedWriteHost, RpcFailure, ZabbixCatalog, ZabbixClient,
    macro_wire_type, rendered_interface_value,
};
use super::source_resolution::{pin_monitoring_query_url, redacted_url};

const WORK_BATCH: i64 = 5;
const DRIFT_SWEEP_LIMIT: i64 = 10;
const LEASE_SECONDS: i64 = 120;
const MAX_ATTEMPTS: i32 = 8;
const CATALOG_MAX_AGE_SECONDS: i64 = 3600;

#[derive(Debug, Clone)]
pub struct PolicyRecord {
    pub id: Uuid,
    pub query_source_id: Uuid,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub name: Option<String>,
    pub enabled: bool,
    pub writer_enabled: bool,
    pub spec: PolicySpec,
    pub revision: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone)]
pub struct PolicyInput {
    pub query_source_id: Uuid,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub name: Option<String>,
    pub enabled: bool,
    pub spec: PolicySpec,
}

#[derive(Debug, Clone)]
pub struct SourceRecord {
    pub id: Uuid,
    pub name: String,
    pub query_url: String,
    pub timeout_ms: i32,
    pub options: Value,
    pub writer_secret_id: Option<Uuid>,
    pub read_secret_id: Option<Uuid>,
    pub catalog_version: Option<String>,
}

impl SourceRecord {
    /// The one secret that may be sent to Zabbix for this call. Writer-first is
    /// mandatory for writes; read-only callers may fall back to the read token.
    /// Lead authorizes exactly this returned UUID before invoking a service.
    pub fn rpc_secret_id(&self, require_writer: bool) -> Result<Uuid, AppError> {
        match (self.writer_secret_id, self.read_secret_id) {
            (Some(writer), _) => Ok(writer),
            (None, Some(reader)) if !require_writer => Ok(reader),
            (None, _) => Err(AppError::Validation(
                "No writer credential is bound to this Zabbix source".to_string(),
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BindingRecord {
    pub id: Uuid,
    pub query_source_id: Uuid,
    pub source_name: String,
    pub object_kind: String,
    pub object_id: Uuid,
    pub object_name: String,
    pub zabbix_hostid: Option<String>,
    pub state: String,
    pub managed: bool,
    pub revision: i64,
    pub applied_revision: Option<i64>,
    pub desired_hash: Option<String>,
    pub remote_name: Option<String>,
    pub last_error: Option<String>,
    pub last_synced_at: Option<chrono::DateTime<chrono::Utc>>,
    pub retired_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JournalRecord {
    pub id: Uuid,
    pub binding_id: Uuid,
    pub action: String,
    pub outcome: String,
    pub revision: Option<i64>,
    pub summary: String,
    pub error_code: Option<String>,
    pub details: Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlanChange {
    pub action: String,
    pub target: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreviewResult {
    pub source_id: Uuid,
    pub object_kind: String,
    pub object_id: Uuid,
    pub object_name: String,
    pub has_policy: bool,
    pub writer_enabled: bool,
    pub policy_revision: Option<i64>,
    pub matching_policy_ids: Vec<Uuid>,
    pub desired: Option<Value>,
    pub desired_hash: Option<String>,
    pub current_hostid: Option<String>,
    pub current_name: Option<String>,
    pub owned_by_piping: bool,
    pub can_activate: bool,
    pub activation_blockers: Vec<String>,
    pub conflicts: Vec<String>,
    pub warnings: Vec<String>,
    pub changes: Vec<PlanChange>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProvisioningSummary {
    pub total: i64,
    pub active: i64,
    pub pending: i64,
    pub paused: i64,
    pub conflict: i64,
    pub uncertain: i64,
    pub error: i64,
    pub missing: i64,
    pub retired: i64,
    pub due_work: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ReconcileSummary {
    pub claimed: usize,
    pub applied: usize,
    pub adopted: usize,
    pub retired: usize,
    pub skipped: usize,
    pub conflicts: usize,
    pub uncertain: usize,
    pub failed: usize,
    pub drift_enqueued: i64,
    pub bindings_created: i64,
    pub bindings_renamed: i64,
}

pub async fn instance_id(pool: &PgPool) -> Result<Uuid, AppError> {
    let row =
        sqlx::query("SELECT instance_id FROM monitoring_provisioning_identity WHERE singleton")
            .fetch_one(pool)
            .await?;
    Ok(row.try_get("instance_id")?)
}

pub async fn list_policies(
    pool: &PgPool,
    source_id: Option<Uuid>,
) -> Result<Vec<PolicyRecord>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT id, query_source_id, scope_type, scope_id, name, enabled,
               writer_enabled, spec, revision, created_at, updated_at
        FROM monitoring_provisioning_policy
        WHERE ($1::uuid IS NULL OR query_source_id = $1)
        ORDER BY query_source_id, scope_type, scope_id NULLS FIRST, id
        "#,
    )
    .bind(source_id)
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(policy_record).collect()
}

fn policy_record(row: sqlx::postgres::PgRow) -> Result<PolicyRecord, AppError> {
    let spec: Value = row.try_get("spec")?;
    let spec = serde_json::from_value(spec)
        .map_err(|error| AppError::Validation(format!("Stored policy spec is invalid: {error}")))?;
    Ok(PolicyRecord {
        id: row.try_get("id")?,
        query_source_id: row.try_get("query_source_id")?,
        scope_type: row.try_get("scope_type")?,
        scope_id: row.try_get("scope_id")?,
        name: row.try_get("name")?,
        enabled: row.try_get("enabled")?,
        writer_enabled: row.try_get("writer_enabled")?,
        spec,
        revision: row.try_get("revision")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

async fn ensure_zabbix_source(pool: &PgPool, source_id: Uuid) -> Result<(), AppError> {
    let row = sqlx::query("SELECT source_type FROM monitoring_query_source WHERE id = $1")
        .bind(source_id)
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Err(AppError::NotFound("Query source not found".to_string()));
    };
    let source_type: String = row.try_get("source_type")?;
    if source_type != "zabbix" {
        return Err(AppError::Validation(
            "Provisioning policies require a zabbix query source".to_string(),
        ));
    }
    Ok(())
}

pub async fn create_policy(pool: &PgPool, input: PolicyInput) -> Result<PolicyRecord, AppError> {
    ensure_zabbix_source(pool, input.query_source_id).await?;
    validate_policy_spec(&input.spec).map_err(AppError::Validation)?;
    let spec = serde_json::to_value(&input.spec)
        .map_err(|error| AppError::Validation(error.to_string()))?;
    let row = sqlx::query(
        r#"
        INSERT INTO monitoring_provisioning_policy
            (query_source_id, scope_type, scope_id, name, enabled, spec)
        VALUES ($1, $2, $3, $4, $5, $6)
        RETURNING id, query_source_id, scope_type, scope_id, name, enabled,
                  writer_enabled, spec, revision, created_at, updated_at
        "#,
    )
    .bind(input.query_source_id)
    .bind(&input.scope_type)
    .bind(input.scope_id)
    .bind(&input.name)
    .bind(input.enabled)
    .bind(spec)
    .fetch_one(pool)
    .await
    .map_err(classify_policy_conflict)?;
    policy_record(row)
}

pub async fn update_policy(
    pool: &PgPool,
    id: Uuid,
    input: PolicyInput,
) -> Result<Option<PolicyRecord>, AppError> {
    ensure_zabbix_source(pool, input.query_source_id).await?;
    validate_policy_spec(&input.spec).map_err(AppError::Validation)?;
    let spec = serde_json::to_value(&input.spec)
        .map_err(|error| AppError::Validation(error.to_string()))?;
    let row = sqlx::query(
        r#"
        UPDATE monitoring_provisioning_policy
        SET query_source_id = $2, scope_type = $3, scope_id = $4,
            name = $5, enabled = $6, spec = $7
        WHERE id = $1
        RETURNING id, query_source_id, scope_type, scope_id, name, enabled,
                  writer_enabled, spec, revision, created_at, updated_at
        "#,
    )
    .bind(id)
    .bind(input.query_source_id)
    .bind(&input.scope_type)
    .bind(input.scope_id)
    .bind(&input.name)
    .bind(input.enabled)
    .bind(spec)
    .fetch_optional(pool)
    .await
    .map_err(classify_policy_conflict)?;
    row.map(policy_record).transpose()
}

pub async fn delete_policy(pool: &PgPool, id: Uuid) -> Result<bool, AppError> {
    let result = sqlx::query("DELETE FROM monitoring_provisioning_policy WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

fn classify_policy_conflict(error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(database_error) = &error
        && database_error.code().as_deref() == Some("23505")
    {
        return AppError::Validation(
            "A provisioning policy already exists for this source and scope".to_string(),
        );
    }
    AppError::DatabaseSource(error)
}

pub async fn load_source(pool: &PgPool, source_id: Uuid) -> Result<SourceRecord, AppError> {
    let row = sqlx::query(
        r#"
        SELECT s.id, s.name, s.query_url, s.timeout_ms, s.options,
               writer.secret_id AS writer_secret_id,
               reader.secret_id AS read_secret_id,
               catalog.api_version AS catalog_version
        FROM monitoring_query_source s
        LEFT JOIN secret_usage_binding writer
          ON writer.consumer_type = 'monitoring_query_source'
         AND writer.consumer_id = s.id
         AND writer.field_key = 'writer_token'
        LEFT JOIN secret_usage_binding reader
          ON reader.consumer_type = 'monitoring_query_source'
         AND reader.consumer_id = s.id
         AND reader.field_key = 'bearer_token'
        LEFT JOIN monitoring_zabbix_catalog catalog ON catalog.query_source_id = s.id
        WHERE s.id = $1 AND s.source_type = 'zabbix'
        "#,
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Err(AppError::NotFound(
            "Zabbix query source not found".to_string(),
        ));
    };
    Ok(SourceRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        query_url: row.try_get("query_url")?,
        timeout_ms: row.try_get("timeout_ms")?,
        options: row.try_get("options")?,
        writer_secret_id: row.try_get("writer_secret_id")?,
        read_secret_id: row.try_get("read_secret_id")?,
        catalog_version: row.try_get("catalog_version")?,
    })
}

pub async fn set_writer_credential(
    pool: &PgPool,
    source_id: Uuid,
    secret_id: Option<Uuid>,
) -> Result<(), AppError> {
    ensure_zabbix_source(pool, source_id).await?;
    if let Some(secret_id) = secret_id {
        let row = sqlx::query("SELECT kind FROM secrets_variable WHERE id = $1")
            .bind(secret_id)
            .fetch_optional(pool)
            .await?;
        let Some(row) = row else {
            return Err(AppError::NotFound("Named secret not found".to_string()));
        };
        let kind: String = row.try_get("kind")?;
        if kind != "named" {
            return Err(AppError::Validation(
                "The provisioning writer credential must be a named secret".to_string(),
            ));
        }
        sqlx::query(
            r#"
            INSERT INTO secret_usage_binding
                (consumer_type, consumer_id, field_key,
                 owner_scope_type, owner_scope_id, secret_id)
            VALUES ('monitoring_query_source', $1, 'writer_token',
                    'monitoring_query_source', $1, $2)
            ON CONFLICT (consumer_type, consumer_id, field_key)
            DO UPDATE SET secret_id = EXCLUDED.secret_id, updated_at = now()
            "#,
        )
        .bind(source_id)
        .bind(secret_id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            r#"
            DELETE FROM secret_usage_binding
            WHERE consumer_type = 'monitoring_query_source'
              AND consumer_id = $1
              AND field_key = 'writer_token'
            "#,
        )
        .bind(source_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

pub async fn writer_credential_bound(pool: &PgPool, source_id: Uuid) -> Result<bool, AppError> {
    ensure_zabbix_source(pool, source_id).await?;
    let row = sqlx::query(
        r#"
        SELECT secret_id FROM secret_usage_binding
        WHERE consumer_type = 'monitoring_query_source'
          AND consumer_id = $1
          AND field_key = 'writer_token'
        "#,
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.is_some())
}

pub async fn activate_policy(
    pool: &PgPool,
    id: Uuid,
    preview_revision: i64,
    confirm: bool,
) -> Result<PolicyRecord, AppError> {
    if !confirm {
        return Err(AppError::Validation(
            "Writer activation requires explicit confirmation".to_string(),
        ));
    }
    let policy = get_policy(pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound("Provisioning policy not found".to_string()))?;
    if policy.revision != preview_revision {
        return Err(AppError::Validation(
            "The policy changed after the preview; run the preview again".to_string(),
        ));
    }
    let source = load_source(pool, policy.query_source_id).await?;
    let Some(_writer_secret) = source.writer_secret_id else {
        return Err(AppError::Validation(
            "Bind a writer credential to the Zabbix source before activation".to_string(),
        ));
    };
    if !source
        .catalog_version
        .as_deref()
        .is_some_and(is_supported_zabbix_version)
    {
        return Err(AppError::Validation(
            "Refresh the Zabbix catalog and confirm Zabbix 7.0 or newer before activation"
                .to_string(),
        ));
    }
    let row = sqlx::query(
        r#"
        UPDATE monitoring_provisioning_policy
        SET writer_enabled = true, enabled = true
        WHERE id = $1
        RETURNING id, query_source_id, scope_type, scope_id, name, enabled,
                  writer_enabled, spec, revision, created_at, updated_at
        "#,
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    policy_record(row)
}

pub async fn get_policy(pool: &PgPool, id: Uuid) -> Result<Option<PolicyRecord>, AppError> {
    let row = sqlx::query(
        r#"
        SELECT id, query_source_id, scope_type, scope_id, name, enabled,
               writer_enabled, spec, revision, created_at, updated_at
        FROM monitoring_provisioning_policy WHERE id = $1
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(policy_record).transpose()
}

pub fn is_supported_zabbix_version(version: &str) -> bool {
    version
        .trim()
        .split('.')
        .next()
        .and_then(|major| major.parse::<u32>().ok())
        .is_some_and(|major| major >= 7)
}

#[derive(Debug, Clone)]
pub struct ObjectSnapshot {
    pub facts: InventoryFacts,
    pub display_name: String,
}

pub async fn load_object(
    pool: &PgPool,
    kind: &str,
    object_id: Uuid,
) -> Result<Option<ObjectSnapshot>, AppError> {
    let row = match kind {
        "device" => {
            sqlx::query(
                r#"
            SELECT d.name, COALESCE(ip4.address::text, ip6.address::text) AS primary_ip, d.site_id, d.tenant_id,
                   d.role_id, d.status
            FROM dcim_device d
            LEFT JOIN ipam_ipaddress ip4 ON ip4.id = d.primary_ip4_id
            LEFT JOIN ipam_ipaddress ip6 ON ip6.id = d.primary_ip6_id
            WHERE d.id = $1
            "#,
            )
            .bind(object_id)
            .fetch_optional(pool)
            .await?
        }
        "virtual_machine" => {
            sqlx::query(
                r#"
            SELECT vm.name,
                   COALESCE(ip4.address::text, ip6.address::text) AS primary_ip,
                   COALESCE(vm.site_id, vc._site_id) AS site_id,
                   vm.tenant_id, vm.role_id, vm.status
            FROM virtualization_virtualmachine vm
            LEFT JOIN ipam_ipaddress ip4 ON ip4.id = vm.primary_ip4_id
            LEFT JOIN ipam_ipaddress ip6 ON ip6.id = vm.primary_ip6_id
            LEFT JOIN virtualization_cluster vc ON vc.id = vm.cluster_id
            WHERE vm.id = $1
            "#,
            )
            .bind(object_id)
            .fetch_optional(pool)
            .await?
        }
        _ => {
            return Err(AppError::Validation(
                "object_kind must be device or virtual_machine".to_string(),
            ));
        }
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let name: Option<String> = row.try_get("name")?;
    let status: Option<String> = row.try_get("status")?;
    let primary_ip = row
        .try_get::<Option<String>, _>("primary_ip")?
        .map(|value| value.split('/').next().unwrap_or_default().to_string())
        .filter(|value| !value.is_empty());
    let facts = InventoryFacts {
        kind: kind.to_string(),
        object_id,
        name: name.clone().unwrap_or_else(|| object_id.to_string()),
        primary_ip,
        site_id: row.try_get("site_id")?,
        tenant_id: row.try_get("tenant_id")?,
        role_id: row.try_get("role_id")?,
        enabled: status
            .as_deref()
            .is_none_or(|status| !matches!(status, "decommissioned" | "retired")),
    };
    Ok(Some(ObjectSnapshot {
        display_name: facts.name.clone(),
        facts,
    }))
}

pub async fn list_bindings(
    pool: &PgPool,
    source_id: Option<Uuid>,
    include_retired: bool,
) -> Result<Vec<BindingRecord>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT b.id, b.query_source_id, s.name AS source_name, b.object_kind,
               b.object_id, b.object_name, b.zabbix_hostid, b.state, b.managed,
               b.revision, b.applied_revision, b.desired_hash, b.remote_name,
               b.last_error, b.last_synced_at, b.retired_at, b.updated_at
        FROM monitoring_host_binding b
        JOIN monitoring_query_source s ON s.id = b.query_source_id
        WHERE ($1::uuid IS NULL OR b.query_source_id = $1)
          AND ($2 OR b.retired_at IS NULL)
        ORDER BY b.updated_at DESC
        "#,
    )
    .bind(source_id)
    .bind(include_retired)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| BindingRecord {
            id: row.get("id"),
            query_source_id: row.get("query_source_id"),
            source_name: row.get("source_name"),
            object_kind: row.get("object_kind"),
            object_id: row.get("object_id"),
            object_name: row.get("object_name"),
            zabbix_hostid: row.get("zabbix_hostid"),
            state: row.get("state"),
            managed: row.get("managed"),
            revision: row.get("revision"),
            applied_revision: row.get("applied_revision"),
            desired_hash: row.get("desired_hash"),
            remote_name: row.get("remote_name"),
            last_error: row.get("last_error"),
            last_synced_at: row.get("last_synced_at"),
            retired_at: row.get("retired_at"),
            updated_at: row.get("updated_at"),
        })
        .collect())
}

pub async fn list_journal(
    pool: &PgPool,
    binding_id: Option<Uuid>,
    limit: i64,
) -> Result<Vec<JournalRecord>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT id, binding_id, action, outcome, revision, summary, error_code,
               details, created_at
        FROM monitoring_provisioning_journal
        WHERE ($1::uuid IS NULL OR binding_id = $1)
        ORDER BY created_at DESC
        LIMIT $2
        "#,
    )
    .bind(binding_id)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| JournalRecord {
            id: row.get("id"),
            binding_id: row.get("binding_id"),
            action: row.get("action"),
            outcome: row.get("outcome"),
            revision: row.get("revision"),
            summary: row.get("summary"),
            error_code: row.get("error_code"),
            details: row.get("details"),
            created_at: row.get("created_at"),
        })
        .collect())
}

pub async fn summary(pool: &PgPool) -> Result<ProvisioningSummary, AppError> {
    let row = sqlx::query(
        r#"
        SELECT count(*) FILTER (WHERE retired_at IS NULL) AS total,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'active') AS active,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'pending') AS pending,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'paused') AS paused,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'conflict') AS conflict,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'uncertain') AS uncertain,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'error') AS error,
               count(*) FILTER (WHERE retired_at IS NULL AND state = 'missing') AS missing,
               count(*) FILTER (WHERE retired_at IS NOT NULL) AS retired
        FROM monitoring_host_binding
        "#,
    )
    .fetch_one(pool)
    .await?;
    let due_work: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM monitoring_provisioning_work WHERE state IN ('pending','failed','uncertain') AND not_before <= now()",
    )
    .fetch_one(pool)
    .await?;
    Ok(ProvisioningSummary {
        total: row.get("total"),
        active: row.get("active"),
        pending: row.get("pending"),
        paused: row.get("paused"),
        conflict: row.get("conflict"),
        uncertain: row.get("uncertain"),
        error: row.get("error"),
        missing: row.get("missing"),
        retired: row.get("retired"),
        due_work,
    })
}

pub async fn enqueue_binding(pool: &PgPool, binding_id: Uuid) -> Result<(), AppError> {
    sqlx::query("SELECT monitoring_provisioning_bump_binding($1, 'reconcile')")
        .bind(binding_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_binding_state(
    pool: &PgPool,
    binding_id: Uuid,
    state: &str,
) -> Result<bool, AppError> {
    let result = sqlx::query(
        "UPDATE monitoring_host_binding SET state = $2, updated_at = now() WHERE id = $1 AND retired_at IS NULL",
    )
    .bind(binding_id)
    .bind(state)
    .execute(pool)
    .await?;
    if result.rows_affected() > 0 && state == "paused" {
        sqlx::query(
            "UPDATE monitoring_provisioning_work SET state = 'done', lease_owner = NULL, lease_expires_at = NULL, updated_at = now() WHERE binding_id = $1 AND state IN ('pending','leased','failed','uncertain')",
        )
        .bind(binding_id)
        .execute(pool)
        .await?;
    }
    if result.rows_affected() > 0 && state == "pending" {
        enqueue_binding(pool, binding_id).await?;
    }
    Ok(result.rows_affected() > 0)
}

pub async fn retire_binding(pool: &PgPool, binding_id: Uuid) -> Result<bool, AppError> {
    let result = sqlx::query(
        r#"
        INSERT INTO monitoring_provisioning_work (binding_id, action, revision)
        SELECT id, 'retire', revision FROM monitoring_host_binding
        WHERE id = $1 AND retired_at IS NULL
        ON CONFLICT (binding_id)
            WHERE state IN ('pending','leased','failed','uncertain')
        DO UPDATE SET action = 'retire', state = 'pending', not_before = now(),
                      lease_owner = NULL, lease_expires_at = NULL, updated_at = now()
        "#,
    )
    .bind(binding_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn adopt_binding(
    pool: &PgPool,
    secret_store: &dyn SecretStore,
    source: &SourceRecord,
    object_kind: &str,
    object_id: Uuid,
    hostid: &str,
    confirm: bool,
) -> Result<BindingRecord, AppError> {
    if !confirm {
        return Err(AppError::Validation(
            "Adoption requires explicit confirmation after a preview".to_string(),
        ));
    }
    let object = load_object(pool, object_kind, object_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Inventory object not found".to_string()))?;
    let client = build_client(source, secret_store, false).await?;
    let remote = client
        .get_host(hostid)
        .await
        .map_err(provider_error)?
        .ok_or_else(|| AppError::NotFound("Zabbix host not found".to_string()))?;
    if remote.has_ownership_markers() {
        return Err(AppError::Validation(
            "The Zabbix host already has Piping ownership markers; use its existing binding instead of adopting it".to_owned(),
        ));
    }
    let existing = sqlx::query(
        r#"
        SELECT id FROM monitoring_host_binding
        WHERE query_source_id = $1 AND zabbix_hostid = $2 AND retired_at IS NULL
        "#,
    )
    .bind(source.id)
    .bind(hostid)
    .fetch_optional(pool)
    .await?;
    if existing.is_some() {
        return Err(AppError::Validation(
            "This Zabbix host is already bound to a Piping object".to_string(),
        ));
    }
    let row = sqlx::query(
        r#"
        INSERT INTO monitoring_host_binding
            (query_source_id, object_kind, object_id, object_name, zabbix_hostid,
             state, managed, remote_name)
        VALUES ($1, $2, $3, $4, $5, 'pending', true, $6)
        RETURNING id
        "#,
    )
    .bind(source.id)
    .bind(object_kind)
    .bind(object_id)
    .bind(&object.display_name)
    .bind(hostid)
    .bind(&remote.name)
    .fetch_one(pool)
    .await
    .map_err(classify_binding_conflict)?;
    let binding_id: Uuid = row.get("id");
    journal(
        pool,
        binding_id,
        "adopt",
        "adopted",
        None,
        "Existing Zabbix host adopted into Piping management",
        None,
        serde_json::json!({"hostid": hostid}),
    )
    .await?;
    enqueue_binding(pool, binding_id).await?;
    list_bindings(pool, Some(source.id), true)
        .await?
        .into_iter()
        .find(|binding| binding.id == binding_id)
        .ok_or_else(|| AppError::NotFound("Binding not found after adoption".to_string()))
}

fn classify_binding_conflict(error: sqlx::Error) -> AppError {
    if let sqlx::Error::Database(database_error) = &error
        && database_error.code().as_deref() == Some("23505")
    {
        return AppError::Validation(
            "This object or Zabbix host already has an active provisioning binding".to_string(),
        );
    }
    AppError::DatabaseSource(error)
}

fn provider_error(error: super::super::infrastructure::zabbix_provisioning::RpcError) -> AppError {
    match error.failure {
        RpcFailure::Definite => AppError::Validation(error.message),
        RpcFailure::Uncertain => AppError::DatabaseUnavailable(error.message),
    }
}

pub async fn preview(
    pool: &PgPool,
    secret_store: &dyn SecretStore,
    source: &SourceRecord,
    object_kind: &str,
    object_id: Uuid,
) -> Result<PreviewResult, AppError> {
    let object = load_object(pool, object_kind, object_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Inventory object not found".to_string()))?;
    let policies = load_policy_layers(pool, source.id).await?;
    let resolved = resolve_desired_host(&object.facts, &policies).map_err(AppError::Validation)?;
    let mut result = PreviewResult {
        source_id: source.id,
        object_kind: object_kind.to_string(),
        object_id,
        object_name: object.display_name.clone(),
        has_policy: resolved.is_some(),
        writer_enabled: resolved
            .as_ref()
            .is_some_and(|policy| policy.writer_enabled),
        policy_revision: resolved.as_ref().map(|policy| policy.policy_revision),
        matching_policy_ids: resolved
            .as_ref()
            .map(|policy| policy.matching_policy_ids.clone())
            .unwrap_or_default(),
        desired: None,
        desired_hash: None,
        current_hostid: None,
        current_name: None,
        owned_by_piping: false,
        can_activate: false,
        activation_blockers: Vec::new(),
        conflicts: Vec::new(),
        warnings: Vec::new(),
        changes: Vec::new(),
    };
    if source.writer_secret_id.is_none() {
        result
            .activation_blockers
            .push("Bind a writer credential to the Zabbix source".to_string());
    }
    if !source
        .catalog_version
        .as_deref()
        .is_some_and(is_supported_zabbix_version)
    {
        result
            .activation_blockers
            .push("Refresh the catalog and confirm Zabbix 7.0 or newer".to_string());
    }
    let Some(resolved) = resolved else {
        result
            .warnings
            .push("No enabled policy matches this object".to_string());
        return Ok(result);
    };
    result.can_activate = result.activation_blockers.is_empty();
    result.desired = Some(
        serde_json::to_value(&resolved.desired)
            .map_err(|error| AppError::Validation(error.to_string()))?,
    );
    result.desired_hash = Some(desired_hash(&resolved.desired).map_err(AppError::Validation)?);

    let client = match build_client(source, secret_store, false).await {
        Ok(client) => client,
        Err(error) => {
            result
                .warnings
                .push(format!("Zabbix is not reachable for preview: {error}"));
            return Ok(result);
        }
    };
    let binding = active_binding(pool, source.id, object_kind, object_id).await?;
    let remote = match &binding {
        Some(binding) => match &binding.zabbix_hostid {
            Some(hostid) => client.get_host(hostid).await.map_err(provider_error)?,
            None => find_host(&client, object_kind, object_id).await?,
        },
        None => find_host(&client, object_kind, object_id).await?,
    };
    if remote.is_none() {
        match client.find_hosts_by_name(&resolved.desired.name).await {
            Ok(foreign) if !foreign.is_empty() => {
                result.conflicts.push(format!(
                    "Zabbix host `{}` already uses the desired name without Piping ownership",
                    resolved.desired.name
                ));
            }
            Ok(_) => {}
            Err(error) => result
                .warnings
                .push(format!("Name conflict check failed: {}", error.message)),
        }
    }
    if let Some(remote) = remote {
        let marker = format!("{object_kind}:{object_id}");
        result.current_hostid = Some(remote.hostid.clone());
        result.current_name = Some(remote.name.clone());
        result.owned_by_piping = remote.object_marker() == Some(marker.as_str());
        if !result.owned_by_piping {
            result.conflicts.push(format!(
                "Zabbix host `{}` ({}) exists without matching Piping ownership",
                remote.name, remote.hostid
            ));
        }
        result.changes = plan_changes(&resolved.desired, Some(&remote));
    } else {
        result.changes = plan_changes(&resolved.desired, None);
    }
    Ok(result)
}

async fn find_host(
    client: &ZabbixClient,
    object_kind: &str,
    object_id: Uuid,
) -> Result<Option<RemoteHost>, AppError> {
    let owned = client
        .find_hosts_by_object(object_kind, object_id)
        .await
        .map_err(provider_error)?;
    match owned.len() {
        0 => Ok(None),
        1 => Ok(owned.into_iter().next()),
        _ => Err(AppError::Validation(
            "More than one Zabbix host claims this Piping object".to_string(),
        )),
    }
}

async fn build_client(
    source: &SourceRecord,
    secret_store: &dyn SecretStore,
    require_writer: bool,
) -> Result<ZabbixClient, AppError> {
    let secret_id = source.rpc_secret_id(require_writer)?;
    let token = secret_store.get_secret(secret_id).await?;
    let pinned = pin_monitoring_query_url(&source.query_url, &source.options, true)
        .await
        .map_err(|error| AppError::Validation(error.to_string()))?;
    let resolved = ResolvedMetricQuerySource {
        info: LatestMetricSourceInfo {
            name: Some(source.name.clone()),
            source_type: Some("zabbix".to_string()),
            configured_from: "monitoring_domain".to_string(),
            query_url: redacted_url(&source.query_url),
            credential_ref: Some(secret_id.to_string()),
        },
        source_type: "zabbix".to_string(),
        query_url: source.query_url.clone(),
        query_source_id: Some(source.id),
        token: Some(token),
        timeout_ms: u64::try_from(source.timeout_ms).unwrap_or(3000),
        options: source.options.clone(),
        pinned_resolution: Some(pinned),
    };
    ZabbixClient::new(resolved).map_err(AppError::Validation)
}

async fn load_policy_layers(pool: &PgPool, source_id: Uuid) -> Result<Vec<PolicyLayer>, AppError> {
    Ok(list_policies(pool, Some(source_id))
        .await?
        .into_iter()
        .map(|policy| PolicyLayer {
            id: policy.id,
            scope_type: policy.scope_type,
            scope_id: policy.scope_id,
            enabled: policy.enabled,
            writer_enabled: policy.writer_enabled,
            revision: policy.revision,
            spec: policy.spec,
        })
        .collect())
}

pub async fn refresh_catalog(
    pool: &PgPool,
    secret_store: &dyn SecretStore,
    source: &SourceRecord,
) -> Result<ZabbixCatalog, AppError> {
    let client = build_client(source, secret_store, false).await?;
    let source_id = source.id;
    let catalog = client.fetch_catalog().await.map_err(provider_error)?;
    if !is_supported_zabbix_version(&catalog.api_version) {
        return Err(AppError::Validation(format!(
            "Zabbix {} is not supported; provisioning requires 7.0 or newer",
            catalog.api_version
        )));
    }
    sqlx::query(
        r#"
        INSERT INTO monitoring_zabbix_catalog
            (query_source_id, api_version, groups, templates, proxies, proxy_groups, fetched_at)
        VALUES ($1, $2, $3, $4, $5, $6, now())
        ON CONFLICT (query_source_id)
        DO UPDATE SET api_version = EXCLUDED.api_version, groups = EXCLUDED.groups,
                      templates = EXCLUDED.templates, proxies = EXCLUDED.proxies,
                      proxy_groups = EXCLUDED.proxy_groups, fetched_at = now()
        "#,
    )
    .bind(source_id)
    .bind(&catalog.api_version)
    .bind(serde_json::to_value(&catalog.groups).unwrap_or_default())
    .bind(serde_json::to_value(&catalog.templates).unwrap_or_default())
    .bind(serde_json::to_value(&catalog.proxies).unwrap_or_default())
    .bind(serde_json::to_value(&catalog.proxy_groups).unwrap_or_default())
    .execute(pool)
    .await?;
    Ok(catalog)
}

pub async fn stored_catalog(
    pool: &PgPool,
    source_id: Uuid,
) -> Result<Option<(String, Value, chrono::DateTime<chrono::Utc>)>, AppError> {
    let row = sqlx::query(
        "SELECT api_version, jsonb_build_object('groups', groups, 'templates', templates, 'proxies', proxies, 'proxy_groups', proxy_groups) AS catalog, fetched_at FROM monitoring_zabbix_catalog WHERE query_source_id = $1",
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| {
        (
            row.get("api_version"),
            row.get("catalog"),
            row.get("fetched_at"),
        )
    }))
}

fn plan_changes(desired: &DesiredZabbixHost, remote: Option<&RemoteHost>) -> Vec<PlanChange> {
    let Some(remote) = remote else {
        return vec![PlanChange {
            action: "create".to_string(),
            target: desired.name.clone(),
            detail: format!(
                "Create the Zabbix host with {} group(s), {} template(s) and {} interface(s)",
                desired.groups.len(),
                desired.templates.len(),
                desired.interfaces.len()
            ),
        }];
    };
    let mut changes = Vec::new();
    if remote.name != desired.name || remote.host != desired.name {
        changes.push(PlanChange {
            action: "update".to_string(),
            target: "name".to_string(),
            detail: format!("{} -> {}", remote.name, desired.name),
        });
    }
    let desired_status = if desired.enabled { 0 } else { 1 };
    if remote.status != desired_status {
        changes.push(PlanChange {
            action: "update".to_string(),
            target: "status".to_string(),
            detail: format!(
                "{} -> {}",
                if remote.status == 0 {
                    "enabled"
                } else {
                    "disabled"
                },
                if desired.enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
        });
    }
    let remote_groups: BTreeSet<&String> = remote.groups.iter().collect();
    for group in desired
        .groups
        .iter()
        .filter(|group| !remote_groups.contains(group))
    {
        changes.push(PlanChange {
            action: "add".to_string(),
            target: "group".to_string(),
            detail: group.clone(),
        });
    }
    let remote_templates: BTreeSet<&String> = remote.templates.iter().collect();
    for template_id in desired
        .templates
        .iter()
        .filter(|template_id| !remote_templates.contains(template_id))
    {
        changes.push(PlanChange {
            action: "add".to_string(),
            target: "template".to_string(),
            detail: template_id.clone(),
        });
    }
    for interface_spec in &desired.interfaces {
        let expected_type = interface_type(&interface_spec.role);
        if !remote
            .interfaces
            .iter()
            .any(|interface| Some(interface.interface_type) == expected_type)
        {
            changes.push(PlanChange {
                action: "create".to_string(),
                target: "interface".to_string(),
                detail: interface_spec.role.clone(),
            });
        }
    }
    let remote_macro_keys: BTreeSet<&String> = remote
        .macros
        .iter()
        .map(|macro_spec| &macro_spec.key)
        .collect();
    for macro_spec in &desired.macros {
        if !remote_macro_keys.contains(&macro_spec.key) {
            changes.push(PlanChange {
                action: "create".to_string(),
                target: "macro".to_string(),
                detail: macro_spec.key.clone(),
            });
        }
    }
    for tag in &desired.tags {
        if !remote.tags.iter().any(|current| current == tag) {
            changes.push(PlanChange {
                action: "update".to_string(),
                target: "tag".to_string(),
                detail: tag.tag.clone(),
            });
        }
    }
    if remote.object_marker().is_none() {
        changes.push(PlanChange {
            action: "adopt".to_string(),
            target: "ownership".to_string(),
            detail: "Write Piping ownership markers".to_string(),
        });
    }
    changes
}

fn interface_type(role: &str) -> Option<i64> {
    match role {
        "agent" => Some(1),
        "snmp" => Some(2),
        "ipmi" => Some(3),
        "jmx" => Some(4),
        _ => None,
    }
}

struct WorkItem {
    id: Uuid,
    binding_id: Uuid,
    action: String,
    revision: i64,
    attempts: i32,
}

struct Binding {
    id: Uuid,
    query_source_id: Uuid,
    object_kind: String,
    object_id: Uuid,
    zabbix_hostid: Option<String>,
    state: String,
    revision: i64,
    remote_groupids: Vec<String>,
    remote_templateids: Vec<String>,
    remote_interfaces: BTreeMap<String, String>,
    remote_macroids: BTreeMap<String, String>,
}

async fn active_binding(
    pool: &PgPool,
    source_id: Uuid,
    object_kind: &str,
    object_id: Uuid,
) -> Result<Option<BindingRecord>, AppError> {
    Ok(list_bindings(pool, Some(source_id), false)
        .await?
        .into_iter()
        .find(|binding| binding.object_kind == object_kind && binding.object_id == object_id))
}

async fn load_binding(pool: &PgPool, id: Uuid) -> Result<Option<Binding>, AppError> {
    let row = sqlx::query(
        r#"
        SELECT id, query_source_id, object_kind, object_id, zabbix_hostid, state, revision,
               remote_groupids, remote_templateids, remote_interfaces, remote_macroids
        FROM monitoring_host_binding WHERE id = $1 AND retired_at IS NULL
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let remote_groupids: Vec<String> = serde_json::from_value(row.get("remote_groupids"))
        .map_err(|error| AppError::Validation(error.to_string()))?;
    let remote_templateids: Vec<String> = serde_json::from_value(row.get("remote_templateids"))
        .map_err(|error| AppError::Validation(error.to_string()))?;
    let remote_interfaces: BTreeMap<String, String> =
        serde_json::from_value(row.get("remote_interfaces"))
            .map_err(|error| AppError::Validation(error.to_string()))?;
    let remote_macroids: BTreeMap<String, String> =
        serde_json::from_value(row.get("remote_macroids"))
            .map_err(|error| AppError::Validation(error.to_string()))?;
    Ok(Some(Binding {
        id: row.get("id"),
        query_source_id: row.get("query_source_id"),
        object_kind: row.get("object_kind"),
        object_id: row.get("object_id"),
        zabbix_hostid: row.get("zabbix_hostid"),
        state: row.get("state"),
        revision: row.get("revision"),
        remote_groupids,
        remote_templateids,
        remote_interfaces,
        remote_macroids,
    }))
}

async fn claim_work(pool: &PgPool, instance: Uuid) -> Result<Vec<WorkItem>, AppError> {
    sqlx::query(
        "UPDATE monitoring_provisioning_work SET state = 'failed', not_before = now(), lease_owner = NULL, lease_expires_at = NULL, updated_at = now() WHERE state = 'leased' AND lease_expires_at < now()",
    )
    .execute(pool)
    .await?;
    let rows = sqlx::query(
        r#"
        WITH due AS (
            SELECT id FROM monitoring_provisioning_work
            WHERE state IN ('pending', 'failed', 'uncertain')
              AND not_before <= now()
            ORDER BY not_before, id
            LIMIT $2
            FOR UPDATE SKIP LOCKED
        )
        UPDATE monitoring_provisioning_work work
        SET state = 'leased',
            lease_owner = $1,
            lease_expires_at = now() + make_interval(secs => $3),
            attempts = work.attempts + 1,
            updated_at = now()
        FROM due
        WHERE work.id = due.id
        RETURNING work.id, work.binding_id, work.action, work.revision, work.attempts
        "#,
    )
    .bind(instance)
    .bind(WORK_BATCH)
    .bind(LEASE_SECONDS as f64)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| WorkItem {
            id: row.get("id"),
            binding_id: row.get("binding_id"),
            action: row.get("action"),
            revision: row.get("revision"),
            attempts: row.get("attempts"),
        })
        .collect())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DiscoverySummary {
    pub created: i64,
    pub renamed: i64,
    pub matched: i64,
    pub enqueued: i64,
}

const DISCOVERY_STALE_SECONDS: i64 = 300;

/// Create the first durable binding for every inventory object matched by an
/// enabled, writer-enabled policy. This is the only place a binding is born
/// outside explicit adoption; it never calls Zabbix and never matches by name.
///
/// The sweep is claimed through one dirty row. Inventory, policy and source
/// triggers mark it dirty in their own transaction, so a native inventory save
/// never waits for Zabbix. A revision change during the scan leaves the row
/// dirty for the next pass instead of losing a concurrent insert.
pub async fn discovery_sweep(pool: &PgPool) -> Result<DiscoverySummary, AppError> {
    let claimed: Option<i64> = sqlx::query_scalar(
        r#"
        UPDATE monitoring_provisioning_sweep
        SET dirty = false,
            revision = revision + 1,
            last_sweep_at = now(),
            updated_at = now()
        WHERE singleton
          AND (
              dirty
              OR last_sweep_at IS NULL
              OR last_sweep_at < now() - make_interval(secs => $1)
          )
        RETURNING revision
        "#,
    )
    .bind(DISCOVERY_STALE_SECONDS as f64)
    .fetch_optional(pool)
    .await?;
    let Some(claimed_revision) = claimed else {
        return Ok(DiscoverySummary::default());
    };

    let result = sqlx::query(
        r#"
        WITH objects AS (
            SELECT 'device'::text AS kind,
                   d.id,
                   COALESCE(NULLIF(btrim(d.name), ''), d.id::text) AS name,
                   d.site_id,
                   d.tenant_id,
                   d.role_id
            FROM dcim_device d
            UNION ALL
            SELECT 'virtual_machine'::text,
                   vm.id,
                   COALESCE(NULLIF(btrim(vm.name), ''), vm.id::text),
                   COALESCE(vm.site_id, vc._site_id),
                   vm.tenant_id,
                   vm.role_id
            FROM virtualization_virtualmachine vm
            LEFT JOIN virtualization_cluster vc ON vc.id = vm.cluster_id
        ),
        matching AS (
            SELECT DISTINCT p.query_source_id, o.kind, o.id, o.name
            FROM monitoring_provisioning_policy p
            JOIN objects o ON
                (p.scope_type = 'global')
                OR (p.scope_type = 'tenant' AND p.scope_id = o.tenant_id)
                OR (p.scope_type = 'site' AND p.scope_id = o.site_id)
                OR (p.scope_type = 'role' AND p.scope_id = o.role_id)
                OR (p.scope_type = 'device' AND o.kind = 'device' AND p.scope_id = o.id)
                OR (p.scope_type = 'virtual_machine'
                    AND o.kind = 'virtual_machine' AND p.scope_id = o.id)
            WHERE p.enabled AND p.writer_enabled
        ),
        inserted AS (
            INSERT INTO monitoring_host_binding
                (query_source_id, object_kind, object_id, object_name, state, managed)
            SELECT m.query_source_id, m.kind, m.id, m.name, 'pending', true
            FROM matching m
            WHERE NOT EXISTS (
                SELECT 1 FROM monitoring_host_binding b
                WHERE b.query_source_id = m.query_source_id
                  AND b.object_kind = m.kind AND b.object_id = m.id
            )
            ON CONFLICT (query_source_id, object_kind, object_id)
                WHERE retired_at IS NULL
            DO NOTHING
            RETURNING id
        ),
        renamed AS (
            UPDATE monitoring_host_binding b
            SET object_name = m.name, updated_at = now()
            FROM matching m
            WHERE b.query_source_id = m.query_source_id
              AND b.object_kind = m.kind
              AND b.object_id = m.id
              AND b.retired_at IS NULL
              AND b.object_name IS DISTINCT FROM m.name
            RETURNING b.id
        ),
        enqueued AS (
            SELECT id FROM inserted
            UNION ALL
            SELECT id FROM renamed
        ),
        bumped AS (
            SELECT monitoring_provisioning_bump_binding(id, 'reconcile') FROM enqueued
        )
        SELECT (SELECT count(*) FROM inserted)::bigint AS created,
               (SELECT count(*) FROM renamed)::bigint AS renamed,
               (SELECT count(*) FROM matching)::bigint AS matched,
               (SELECT count(*) FROM bumped)::bigint AS enqueued
        "#,
    )
    .fetch_one(pool)
    .await;

    match result {
        Ok(row) => {
            sqlx::query(
                r#"
                UPDATE monitoring_provisioning_sweep
                SET dirty = (revision <> $1),
                    updated_at = now()
                WHERE singleton
                "#,
            )
            .bind(claimed_revision)
            .execute(pool)
            .await?;
            Ok(DiscoverySummary {
                created: row.get("created"),
                renamed: row.get("renamed"),
                matched: row.get("matched"),
                enqueued: row.get("enqueued"),
            })
        }
        Err(error) => {
            let _ = sqlx::query(
                "UPDATE monitoring_provisioning_sweep SET dirty = true, updated_at = now() WHERE singleton",
            )
            .execute(pool)
            .await;
            Err(AppError::DatabaseSource(error))
        }
    }
}

async fn schedule_drift(pool: &PgPool) -> Result<i64, AppError> {
    let result = sqlx::query(
        r#"
        UPDATE monitoring_host_binding
        SET revision = revision + 1, updated_at = now()
        WHERE id IN (
            SELECT b.id FROM monitoring_host_binding b
            WHERE b.retired_at IS NULL
              AND b.state IN ('active', 'pending')
              AND (b.last_synced_at IS NULL OR b.last_synced_at < now() - make_interval(secs => $2))
              AND NOT EXISTS (
                  SELECT 1 FROM monitoring_provisioning_work w
                  WHERE w.binding_id = b.id
                    AND w.state IN ('pending', 'leased', 'failed', 'uncertain')
              )
            ORDER BY b.last_synced_at NULLS FIRST
            LIMIT $1
            FOR UPDATE SKIP LOCKED
        )
        RETURNING id
        "#,
    )
    .bind(DRIFT_SWEEP_LIMIT)
    .bind((CATALOG_MAX_AGE_SECONDS / 4) as f64)
    .fetch_all(pool)
    .await?;
    for row in &result {
        let id: Uuid = row.get("id");
        sqlx::query(
            r#"
            INSERT INTO monitoring_provisioning_work (binding_id, action, revision)
            SELECT id, 'reconcile', revision FROM monitoring_host_binding WHERE id = $1
            ON CONFLICT (binding_id)
                WHERE state IN ('pending','leased','failed','uncertain')
            DO NOTHING
            "#,
        )
        .bind(id)
        .execute(pool)
        .await?;
    }
    Ok(i64::try_from(result.len()).unwrap_or(0))
}

pub async fn reconcile_tick(
    pool: &PgPool,
    secret_store: &dyn SecretStore,
) -> Result<ReconcileSummary, AppError> {
    let instance = instance_id(pool).await?;
    let discovery = discovery_sweep(pool).await?;
    let mut summary = ReconcileSummary {
        bindings_created: discovery.created,
        bindings_renamed: discovery.renamed,
        drift_enqueued: schedule_drift(pool).await?,
        ..ReconcileSummary::default()
    };
    let work = claim_work(pool, instance).await?;
    summary.claimed = work.len();
    for item in work {
        match reconcile_one(pool, secret_store, instance, &item).await {
            Ok(outcome) => match outcome {
                Outcome::Applied => summary.applied += 1,
                Outcome::Adopted => summary.adopted += 1,
                Outcome::Retired => summary.retired += 1,
                Outcome::Skipped => summary.skipped += 1,
                Outcome::Conflict => summary.conflicts += 1,
                Outcome::Uncertain => summary.uncertain += 1,
            },
            Err(error) => {
                summary.failed += 1;
                fail_work(pool, &item, &error.to_string()).await?;
            }
        }
    }
    Ok(summary)
}

enum Outcome {
    Applied,
    Adopted,
    Retired,
    Skipped,
    Conflict,
    Uncertain,
}

async fn reconcile_one(
    pool: &PgPool,
    secret_store: &dyn SecretStore,
    instance: Uuid,
    item: &WorkItem,
) -> Result<Outcome, AppError> {
    let Some(binding) = load_binding(pool, item.binding_id).await? else {
        finish_work(pool, item).await?;
        return Ok(Outcome::Skipped);
    };
    if item.revision != binding.revision {
        // A newer invalidation owns the next pass; do not write stale desired
        // state. The trigger already reset the work row to pending.
        finish_work_if_current(pool, item).await?;
        return Ok(Outcome::Skipped);
    }
    if binding.state == "paused" {
        finish_work(pool, item).await?;
        return Ok(Outcome::Skipped);
    }
    let object = load_object(pool, &binding.object_kind, binding.object_id).await?;
    if item.action == "retire" || object.is_none() {
        return retire_one(pool, secret_store, instance, item, &binding).await;
    }
    let object = object.expect("checked above");
    let source = load_source(pool, binding.query_source_id).await?;
    let policies = load_policy_layers(pool, binding.query_source_id).await?;
    let Some(resolved) =
        resolve_desired_host(&object.facts, &policies).map_err(AppError::Validation)?
    else {
        set_binding(pool, binding.id, "paused", None, None).await?;
        journal(
            pool,
            binding.id,
            "reconcile",
            "paused",
            Some(item.revision),
            "No enabled provisioning policy matches this object",
            None,
            serde_json::json!({}),
        )
        .await?;
        finish_work(pool, item).await?;
        return Ok(Outcome::Skipped);
    };
    if !resolved.writer_enabled {
        set_binding(pool, binding.id, "paused", None, None).await?;
        journal(
            pool,
            binding.id,
            "reconcile",
            "paused",
            Some(item.revision),
            "Writer activation is off for every matching policy",
            None,
            serde_json::json!({}),
        )
        .await?;
        finish_work(pool, item).await?;
        return Ok(Outcome::Skipped);
    }
    let client = build_client(&source, secret_store, true).await?;
    if source
        .catalog_version
        .as_deref()
        .is_none_or(|version| !is_supported_zabbix_version(version))
    {
        return Err(AppError::Validation(
            "Zabbix catalog is missing or older than 7.0; refresh it before reconciling"
                .to_string(),
        ));
    }

    let ownership = Ownership {
        instance_id: instance,
        binding_id: binding.id,
        object_kind: binding.object_kind.clone(),
        object_id: binding.object_id,
    };

    let mut hostid = binding.zabbix_hostid.clone();
    let mut remote = match &hostid {
        Some(hostid) => match client.get_host(hostid).await.map_err(provider_error)? {
            Some(remote) => Some(remote),
            None => {
                set_binding_error(
                    pool,
                    binding.id,
                    "missing",
                    "Bound Zabbix host no longer exists",
                )
                .await?;
                journal(
                    pool,
                    binding.id,
                    "reconcile",
                    "error",
                    Some(item.revision),
                    "Bound Zabbix host no longer exists; it will not be recreated automatically",
                    Some("host_missing"),
                    serde_json::json!({"hostid": hostid}),
                )
                .await?;
                finish_work(pool, item).await?;
                return Ok(Outcome::Conflict);
            }
        },
        None => {
            let owned = client
                .find_hosts_by_object(&binding.object_kind, binding.object_id)
                .await
                .map_err(provider_error)?;
            match owned.len() {
                0 => None,
                1 => {
                    let remote = owned.into_iter().next().expect("one host");
                    hostid = Some(remote.hostid.clone());
                    set_binding_hostid(pool, binding.id, &remote.hostid).await?;
                    journal(
                        pool,
                        binding.id,
                        "reconcile",
                        "adopted",
                        Some(item.revision),
                        "Recovered an existing owned Zabbix host before create",
                        None,
                        serde_json::json!({"hostid": remote.hostid}),
                    )
                    .await?;
                    Some(remote)
                }
                _ => {
                    set_binding_error(
                        pool,
                        binding.id,
                        "conflict",
                        "More than one Zabbix host claims this Piping object",
                    )
                    .await?;
                    journal(
                        pool,
                        binding.id,
                        "reconcile",
                        "conflict",
                        Some(item.revision),
                        "More than one Zabbix host carries this Piping object marker",
                        Some("duplicate_ownership"),
                        serde_json::json!({}),
                    )
                    .await?;
                    finish_work(pool, item).await?;
                    return Ok(Outcome::Conflict);
                }
            }
        }
    };

    if remote.is_none() {
        let same_name = client
            .find_hosts_by_name(&resolved.desired.name)
            .await
            .map_err(provider_error)?;
        if !same_name.is_empty() {
            set_binding_error(
                pool,
                binding.id,
                "conflict",
                "A Zabbix host with this name exists without Piping ownership",
            )
            .await?;
            journal(
                pool,
                binding.id,
                "reconcile",
                "conflict",
                Some(item.revision),
                "A foreign Zabbix host already uses the desired name",
                Some("foreign_name"),
                serde_json::json!({"hostids": same_name.iter().map(|host| host.hostid.clone()).collect::<Vec<_>>()}),
            )
            .await?;
            finish_work(pool, item).await?;
            return Ok(Outcome::Conflict);
        }
    }

    let write = resolve_secrets(&resolved.desired, secret_store).await?;
    if current_binding_state(pool, binding.id).await?.as_deref() == Some("paused") {
        finish_work(pool, item).await?;
        return Ok(Outcome::Skipped);
    }
    let mut created = false;
    let remote = match remote.take() {
        Some(remote) => Some(remote),
        None => {
            let outcome =
                create_with_recovery(pool, &client, &binding, &object, &write, &ownership, item)
                    .await?;
            match outcome {
                CreateOutcome::Created(hostid) => {
                    set_binding_hostid(pool, binding.id, &hostid).await?;
                    created = true;
                    client.get_host(&hostid).await.map_err(provider_error)?
                }
                CreateOutcome::Recovered(hostid) => {
                    set_binding_hostid(pool, binding.id, &hostid).await?;
                    client.get_host(&hostid).await.map_err(provider_error)?
                }
                CreateOutcome::Uncertain => {
                    set_binding_error(pool, binding.id, "uncertain", "Create result is unknown")
                        .await?;
                    mark_uncertain(pool, item).await?;
                    journal(
                        pool,
                        binding.id,
                        "reconcile",
                        "uncertain",
                        Some(item.revision),
                        "Zabbix host.create did not answer; ownership will be checked before retry",
                        Some("create_uncertain"),
                        serde_json::json!({}),
                    )
                    .await?;
                    return Ok(Outcome::Uncertain);
                }
            }
        }
    };
    let Some(mut remote) = remote else {
        return Err(AppError::Validation(
            "Zabbix host disappeared immediately after creation".to_string(),
        ));
    };

    if !remote.is_owned_by(&ownership) {
        if remote.has_ownership_markers() {
            set_binding_error(
                pool,
                binding.id,
                "conflict",
                "Zabbix host ownership markers belong to another binding",
            )
            .await?;
            finish_work(pool, item).await?;
            return Ok(Outcome::Conflict);
        }
    }

    apply_differences(pool, &client, &binding, &remote, &write, &ownership).await?;
    let verified = client
        .get_host(&remote.hostid)
        .await
        .map_err(provider_error)?
        .ok_or_else(|| {
            AppError::Validation("Zabbix host vanished during verification".to_string())
        })?;
    if !verified.is_owned_by(&ownership) {
        return Err(AppError::Validation(
            "Zabbix host did not keep Piping ownership markers after the update".to_string(),
        ));
    }
    let desired_hash_value = desired_hash(&resolved.desired).map_err(AppError::Validation)?;
    let remote_interfaces = verified
        .interfaces
        .iter()
        .filter(|interface| {
            resolved
                .desired
                .interfaces
                .iter()
                .any(|spec| interface_type(&spec.role) == Some(interface.interface_type))
        })
        .map(|interface| {
            (
                role_for_type(interface.interface_type).to_string(),
                interface.interfaceid.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let desired_macro_keys: BTreeSet<&String> = resolved
        .desired
        .macros
        .iter()
        .map(|macro_spec| &macro_spec.key)
        .collect();
    let remote_macroids = verified
        .macros
        .iter()
        .filter(|macro_spec| desired_macro_keys.contains(&macro_spec.key))
        .map(|macro_spec| (macro_spec.key.clone(), macro_spec.macroid.clone()))
        .collect::<BTreeMap<_, _>>();
    let finished = sqlx::query(
        r#"
        UPDATE monitoring_host_binding
        SET state = 'active', applied_revision = $2, desired_hash = $3,
            remote_name = $4, remote_groupids = $5, remote_templateids = $6,
            remote_interfaces = $7, remote_macroids = $8, last_error = NULL,
            last_synced_at = now(), updated_at = now()
        WHERE id = $1 AND revision = $2
        "#,
    )
    .bind(binding.id)
    .bind(item.revision)
    .bind(desired_hash_value)
    .bind(&verified.name)
    .bind(serde_json::to_value(&resolved.desired.groups).unwrap_or_default())
    .bind(serde_json::to_value(&resolved.desired.templates).unwrap_or_default())
    .bind(serde_json::to_value(&remote_interfaces).unwrap_or_default())
    .bind(serde_json::to_value(&remote_macroids).unwrap_or_default())
    .execute(pool)
    .await?;
    journal(
        pool,
        binding.id,
        "reconcile",
        "applied",
        Some(item.revision),
        if created { "Created and verified Zabbix host" } else { "Applied desired Zabbix host state" },
        None,
        serde_json::json!({"hostid": verified.hostid, "stale_after_write": finished.rows_affected() == 0}),
    )
    .await?;
    finish_work_if_current(pool, item).await?;
    remote.name = verified.name;
    if created {
        Ok(Outcome::Adopted)
    } else {
        Ok(Outcome::Applied)
    }
}

fn role_for_type(interface_type: i64) -> &'static str {
    match interface_type {
        1 => "agent",
        2 => "snmp",
        3 => "ipmi",
        4 => "jmx",
        _ => "agent",
    }
}

enum CreateOutcome {
    Created(String),
    Recovered(String),
    Uncertain,
}

async fn create_with_recovery(
    pool: &PgPool,
    client: &ZabbixClient,
    binding: &Binding,
    object: &ObjectSnapshot,
    write: &ResolvedWriteHost,
    ownership: &Ownership,
    item: &WorkItem,
) -> Result<CreateOutcome, AppError> {
    let request_hash = desired_hash(&write.desired).map_err(AppError::Validation)?;
    let operation = sqlx::query(
        r#"
        INSERT INTO monitoring_provisioning_operation (binding_id, method, request_hash, state)
        VALUES ($1, 'host.create', $2, 'prepared')
        RETURNING id
        "#,
    )
    .bind(binding.id)
    .bind(&request_hash)
    .fetch_one(pool)
    .await?;
    let operation_id: Uuid = operation.get("id");
    match client.create_host(write, ownership).await {
        Ok(hostid) => {
            sqlx::query(
                "UPDATE monitoring_provisioning_operation SET state = 'succeeded', zabbix_hostid = $2, updated_at = now() WHERE id = $1",
            )
            .bind(operation_id)
            .bind(&hostid)
            .execute(pool)
            .await?;
            journal(
                pool,
                binding.id,
                "host.create",
                "applied",
                Some(item.revision),
                "Zabbix host created",
                None,
                serde_json::json!({"hostid": hostid, "object": object.display_name}),
            )
            .await?;
            Ok(CreateOutcome::Created(hostid))
        }
        Err(error) if error.failure == RpcFailure::Uncertain => {
            sqlx::query(
                "UPDATE monitoring_provisioning_operation SET state = 'sent_unknown', updated_at = now() WHERE id = $1",
            )
            .bind(operation_id)
            .execute(pool)
            .await?;
            let recovered = client
                .find_hosts_by_object(&binding.object_kind, binding.object_id)
                .await
                .map_err(provider_error)?;
            if recovered.len() == 1 {
                let hostid = recovered[0].hostid.clone();
                sqlx::query(
                    "UPDATE monitoring_provisioning_operation SET state = 'succeeded', zabbix_hostid = $2, updated_at = now() WHERE id = $1",
                )
                .bind(operation_id)
                .bind(&hostid)
                .execute(pool)
                .await?;
                journal(
                    pool,
                    binding.id,
                    "host.create",
                    "adopted",
                    Some(item.revision),
                    "Recovered a created host after an uncertain response",
                    None,
                    serde_json::json!({"hostid": hostid}),
                )
                .await?;
                return Ok(CreateOutcome::Recovered(hostid));
            }
            let _ = error.message;
            Ok(CreateOutcome::Uncertain)
        }
        Err(error) => {
            sqlx::query(
                "UPDATE monitoring_provisioning_operation SET state = 'failed_no_send', updated_at = now() WHERE id = $1",
            )
            .bind(operation_id)
            .execute(pool)
            .await?;
            Err(provider_error(error))
        }
    }
}

async fn resolve_secrets(
    desired: &DesiredZabbixHost,
    secret_store: &dyn SecretStore,
) -> Result<ResolvedWriteHost, AppError> {
    let mut write = ResolvedWriteHost {
        desired: desired.clone(),
        macro_values: BTreeMap::new(),
        snmp_community: BTreeMap::new(),
        snmp_auth: BTreeMap::new(),
        tls_psk: None,
    };
    for macro_spec in &desired.macros {
        let value = match (&macro_spec.value, macro_spec.secret_ref) {
            (Some(value), None) => value.clone(),
            (None, Some(secret_id)) => secret_store.get_secret(secret_id).await?,
            _ => {
                return Err(AppError::Validation(format!(
                    "Macro `{}` has an invalid value/secret reference",
                    macro_spec.key
                )));
            }
        };
        write.macro_values.insert(macro_spec.key.clone(), value);
    }
    for interface_spec in &desired.interfaces {
        let Some(snmp) = &interface_spec.snmp else {
            continue;
        };
        if snmp.version == "3" {
            let auth = match snmp.auth_passphrase_secret_ref {
                Some(secret_id) => secret_store.get_secret(secret_id).await?,
                None => String::new(),
            };
            let privacy = match snmp.priv_passphrase_secret_ref {
                Some(secret_id) => secret_store.get_secret(secret_id).await?,
                None => String::new(),
            };
            write
                .snmp_auth
                .insert(interface_spec.role.clone(), (auth, privacy));
        } else {
            let community = match (&snmp.community_macro_ref, snmp.community_secret_ref) {
                (Some(value), None) => value.clone(),
                (None, Some(secret_id)) => secret_store.get_secret(secret_id).await?,
                _ => {
                    return Err(AppError::Validation(
                        "SNMP community is not configured".to_string(),
                    ));
                }
            };
            write
                .snmp_community
                .insert(interface_spec.role.clone(), community);
        }
    }
    if let Some(secret_id) = desired.tls.psk_secret_ref {
        write.tls_psk = Some(secret_store.get_secret(secret_id).await?);
    }
    Ok(write)
}

/// Whether one managed macro needs a remote write. The type comparison uses the
/// exact numeric type the writer sends, not an "is secret" projection: an
/// operator's valid vault macro (2) must be corrected to the desired text type
/// (0) when the value already matches, and equal type plus equal value stays a
/// no-op. Unmanaged macros are never passed to this decision.
fn macro_update_required(remote: &RemoteMacro, value: &str, desired_type: i64) -> bool {
    remote.value != value || remote.macro_type != desired_type
}

async fn apply_differences(
    pool: &PgPool,
    client: &ZabbixClient,
    binding: &Binding,
    remote: &RemoteHost,
    write: &ResolvedWriteHost,
    ownership: &Ownership,
) -> Result<(), AppError> {
    let desired = &write.desired;

    // Scalars first: name/status/proxy/TLS/inventory. Inventory is merged with
    // the foreign fields that already exist so a manual value is not erased.
    let mut scalar_write = write.clone();
    if let Some(inventory) = &desired.inventory {
        let mut fields = remote.inventory.clone();
        for (key, value) in &inventory.fields {
            fields.insert(key.clone(), value.clone());
        }
        let mut merged = inventory.clone();
        merged.fields = fields;
        scalar_write.desired.inventory = Some(merged);
    }
    client
        .update_host(&remote.hostid, &scalar_write, ownership)
        .await
        .map_err(provider_error)?;

    // Managed groups/templates. Only ids that were previously managed are
    // removed, so a foreign group or template added by an operator survives.
    let actual_groups: BTreeSet<String> = remote.groups.iter().cloned().collect();
    let desired_groups: BTreeSet<String> = desired.groups.iter().cloned().collect();
    let managed_groups: BTreeSet<String> = binding.remote_groupids.iter().cloned().collect();
    let groups_add: Vec<String> = desired_groups
        .iter()
        .filter(|group| !actual_groups.contains(*group))
        .cloned()
        .collect();
    let groups_remove: Vec<String> = managed_groups
        .iter()
        .filter(|group| !desired_groups.contains(*group) && actual_groups.contains(*group))
        .cloned()
        .collect();
    let actual_templates: BTreeSet<String> = remote.templates.iter().cloned().collect();
    let desired_templates: BTreeSet<String> = desired.templates.iter().cloned().collect();
    let managed_templates: BTreeSet<String> = binding.remote_templateids.iter().cloned().collect();
    let templates_add: Vec<String> = desired_templates
        .iter()
        .filter(|template_id| !actual_templates.contains(*template_id))
        .cloned()
        .collect();
    let templates_remove: Vec<String> = if desired.template_removal == "keep" {
        Vec::new()
    } else {
        managed_templates
            .iter()
            .filter(|template_id| {
                !desired_templates.contains(*template_id) && actual_templates.contains(*template_id)
            })
            .cloned()
            .collect()
    };
    let (templates_unlink, templates_clear) = match desired.template_removal.as_str() {
        "clear" => (Vec::new(), templates_remove),
        "unlink" => (templates_remove, Vec::new()),
        _ => (Vec::new(), Vec::new()),
    };
    client
        .mass_add(&remote.hostid, &groups_add, &templates_add)
        .await
        .map_err(provider_error)?;
    client
        .mass_remove(
            &remote.hostid,
            &groups_remove,
            &templates_unlink,
            &templates_clear,
        )
        .await
        .map_err(provider_error)?;

    // Interfaces: match by type, keep the id in the binding for point updates.
    let mut interface_ids = BTreeMap::new();
    for interface_spec in &desired.interfaces {
        let expected_type = interface_type(&interface_spec.role);
        let existing = remote
            .interfaces
            .iter()
            .find(|interface| Some(interface.interface_type) == expected_type);
        let value = rendered_interface_value(interface_spec, write, true);
        match existing {
            Some(interface) => {
                client
                    .update_interface(&interface.interfaceid, value)
                    .await
                    .map_err(provider_error)?;
                interface_ids.insert(interface_spec.role.clone(), interface.interfaceid.clone());
            }
            None => {
                let interfaceid = client
                    .create_interface(&remote.hostid, interface_spec, value)
                    .await
                    .map_err(provider_error)?;
                interface_ids.insert(interface_spec.role.clone(), interfaceid);
            }
        }
    }
    let managed_interface_ids = binding
        .remote_interfaces
        .values()
        .cloned()
        .collect::<BTreeSet<_>>();
    let desired_interface_ids = interface_ids.values().cloned().collect::<BTreeSet<_>>();
    let delete_interfaces: Vec<String> = managed_interface_ids
        .difference(&desired_interface_ids)
        .cloned()
        .collect();
    client
        .delete_interfaces(&delete_interfaces)
        .await
        .map_err(provider_error)?;

    // Macros: only the previously managed keys are removed.
    let remote_macros: BTreeMap<&str, &RemoteMacro> = remote
        .macros
        .iter()
        .map(|macro_spec| (macro_spec.key.as_str(), macro_spec))
        .collect();
    for macro_spec in &desired.macros {
        let value = write
            .macro_values
            .get(&macro_spec.key)
            .cloned()
            .unwrap_or_default();
        let desired_macro_type = macro_wire_type(macro_spec);
        match remote_macros.get(macro_spec.key.as_str()) {
            Some(remote_macro) => {
                if macro_update_required(remote_macro, &value, desired_macro_type) {
                    client
                        .update_macro(&remote_macro.macroid, &value, desired_macro_type)
                        .await
                        .map_err(provider_error)?;
                }
            }
            None => {
                client
                    .create_macro(&remote.hostid, macro_spec, &value)
                    .await
                    .map_err(provider_error)?;
            }
        }
    }
    let desired_macro_keys: BTreeSet<&String> = desired
        .macros
        .iter()
        .map(|macro_spec| &macro_spec.key)
        .collect();
    let delete_macros: Vec<String> = binding
        .remote_macroids
        .iter()
        .filter(|(key, _)| !desired_macro_keys.contains(key))
        .map(|(_, macroid)| macroid.clone())
        .collect();
    client
        .delete_macros(&delete_macros)
        .await
        .map_err(provider_error)?;

    // Tags: preserve foreign names, replace our managed names and markers.
    let mut tags: BTreeMap<String, String> = remote
        .tags
        .iter()
        .filter(|tag| !tag.tag.starts_with("piping."))
        .map(|tag| (tag.tag.clone(), tag.value.clone()))
        .collect();
    for tag in &desired.tags {
        tags.insert(tag.tag.clone(), tag.value.clone());
    }
    for tag in ownership.tags() {
        tags.insert(tag.tag, tag.value);
    }
    let merged_tags: Vec<TagSpec> = tags
        .into_iter()
        .map(|(tag, value)| TagSpec { tag, value })
        .collect();
    if merged_tags != remote.tags {
        client
            .update_tags(&remote.hostid, &merged_tags)
            .await
            .map_err(provider_error)?;
    }
    let _ = pool;
    Ok(())
}

async fn retire_one(
    pool: &PgPool,
    secret_store: &dyn SecretStore,
    _instance: Uuid,
    item: &WorkItem,
    binding: &Binding,
) -> Result<Outcome, AppError> {
    let source = load_source(pool, binding.query_source_id).await?;
    if let Some(hostid) = &binding.zabbix_hostid {
        match build_client(&source, secret_store, true).await {
            Ok(client) => {
                if let Some(remote) = client.get_host(hostid).await.map_err(provider_error)? {
                    let marker = format!("{}:{}", binding.object_kind, binding.object_id);
                    if remote.object_marker() == Some(marker.as_str()) {
                        client.disable_host(hostid).await.map_err(provider_error)?;
                    }
                }
            }
            Err(error) => {
                // Missing writer credentials must not leave an unaccounted
                // active host, but they also must not delete history.
                journal(
                    pool,
                    binding.id,
                    "retire",
                    "error",
                    Some(item.revision),
                    "Could not reach Zabbix to disable the retired host; it stays managed",
                    Some("retire_unreachable"),
                    serde_json::json!({"error": error.to_string()}),
                )
                .await?;
                return Err(error);
            }
        }
    }
    sqlx::query(
        r#"
        UPDATE monitoring_host_binding
        SET state = 'retired', managed = false, retired_at = now(), updated_at = now()
        WHERE id = $1 AND retired_at IS NULL
        "#,
    )
    .bind(binding.id)
    .execute(pool)
    .await?;
    journal(
        pool,
        binding.id,
        "retire",
        "retired",
        Some(item.revision),
        "Binding retired; the Zabbix host was disabled and its history preserved",
        None,
        serde_json::json!({"hostid": binding.zabbix_hostid}),
    )
    .await?;
    finish_work(pool, item).await?;
    Ok(Outcome::Retired)
}

async fn finish_work(pool: &PgPool, item: &WorkItem) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE monitoring_provisioning_work SET state = 'done', lease_owner = NULL, lease_expires_at = NULL, updated_at = now() WHERE id = $1 AND state = 'leased'",
    )
    .bind(item.id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn finish_work_if_current(pool: &PgPool, item: &WorkItem) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE monitoring_provisioning_work SET state = 'done', lease_owner = NULL, lease_expires_at = NULL, updated_at = now() WHERE id = $1 AND revision = $2 AND state = 'leased'",
    )
    .bind(item.id)
    .bind(item.revision)
    .execute(pool)
    .await?;
    Ok(())
}

async fn mark_uncertain(pool: &PgPool, item: &WorkItem) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE monitoring_provisioning_work SET state = 'uncertain', not_before = now() + make_interval(secs => 30), lease_owner = NULL, lease_expires_at = NULL, updated_at = now() WHERE id = $1 AND state = 'leased'",
    )
    .bind(item.id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn fail_work(pool: &PgPool, item: &WorkItem, error: &str) -> Result<(), AppError> {
    let backoff = 30_i64.saturating_mul(1_i64 << item.attempts.min(6) as u32);
    sqlx::query(
        r#"
        UPDATE monitoring_provisioning_work
        SET state = CASE WHEN attempts >= $3 THEN 'failed' ELSE 'failed' END,
            not_before = now() + make_interval(secs => $2),
            lease_owner = NULL, lease_expires_at = NULL,
            last_error = $4, updated_at = now()
        WHERE id = $1 AND state = 'leased'
        "#,
    )
    .bind(item.id)
    .bind(backoff as f64)
    .bind(MAX_ATTEMPTS)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

async fn current_binding_state(
    pool: &PgPool,
    binding_id: Uuid,
) -> Result<Option<String>, AppError> {
    let state: Option<String> = sqlx::query_scalar(
        "SELECT state FROM monitoring_host_binding WHERE id = $1 AND retired_at IS NULL",
    )
    .bind(binding_id)
    .fetch_optional(pool)
    .await?;
    Ok(state)
}

async fn set_binding_hostid(pool: &PgPool, binding_id: Uuid, hostid: &str) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE monitoring_host_binding SET zabbix_hostid = $2, updated_at = now() WHERE id = $1",
    )
    .bind(binding_id)
    .bind(hostid)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_binding(
    pool: &PgPool,
    binding_id: Uuid,
    state: &str,
    hostid: Option<&str>,
    error: Option<&str>,
) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE monitoring_host_binding SET state = $2, zabbix_hostid = COALESCE($3, zabbix_hostid), last_error = $4, updated_at = now() WHERE id = $1",
    )
    .bind(binding_id)
    .bind(state)
    .bind(hostid)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_binding_error(
    pool: &PgPool,
    binding_id: Uuid,
    state: &str,
    error: &str,
) -> Result<(), AppError> {
    set_binding(pool, binding_id, state, None, Some(error)).await
}

#[allow(clippy::too_many_arguments)]
async fn journal(
    pool: &PgPool,
    binding_id: Uuid,
    action: &str,
    outcome: &str,
    revision: Option<i64>,
    summary: &str,
    error_code: Option<&str>,
    details: Value,
) -> Result<(), AppError> {
    sqlx::query(
        r#"
        INSERT INTO monitoring_provisioning_journal
            (binding_id, action, outcome, revision, summary, error_code, details)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        "#,
    )
    .bind(binding_id)
    .bind(action)
    .bind(outcome)
    .bind(revision)
    .bind(summary)
    .bind(error_code)
    .bind(details)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_zabbix_seven_and_newer_are_supported() {
        assert!(is_supported_zabbix_version("7.0.0"));
        assert!(is_supported_zabbix_version("7.4.12"));
        assert!(is_supported_zabbix_version("8.0.0"));
        assert!(!is_supported_zabbix_version("6.4.0"));
        assert!(!is_supported_zabbix_version("unknown"));
    }

    #[test]
    fn managed_macro_decision_compares_the_exact_written_type() {
        let remote = |value: &str, macro_type: i64| RemoteMacro {
            macroid: "9".to_owned(),
            key: "{$X}".to_owned(),
            value: value.to_owned(),
            macro_type,
        };

        // A valid operator vault macro (2) with the same value is not equivalent
        // to the text type the writer sends, so it must be corrected.
        assert!(macro_update_required(&remote("same", 2), "same", 0));
        // The same confusion for secret (1) against desired text (0).
        assert!(macro_update_required(&remote("same", 1), "same", 0));

        // Equal written type and equal value stay a no-op.
        assert!(!macro_update_required(&remote("same", 0), "same", 0));
        assert!(!macro_update_required(&remote("same", 1), "same", 1));

        // A value difference still updates, including for an unchanged type.
        assert!(macro_update_required(&remote("old", 0), "new", 0));
        assert!(macro_update_required(&remote("old", 1), "new", 1));
    }
}
