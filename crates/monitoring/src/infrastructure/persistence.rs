//! Read-model persistence: batch queries resolving the effective exporter /
//! query-source / alert-source / metric-set configuration for a set of
//! discovered hosts, scoped by host/site/tenant/role.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::search::domain::push_label_rank_order_by;

use super::super::domain::host::{
    MonitoringMetricDescriptor, MonitoringQuerySourceConfig, MonitoringScrapeConfig,
};
use super::super::domain::target_rule::{
    MONITORING_TARGET_RULE_SOURCE_MAX, RuleSource, TargetRuleMatch,
};

/// Allowed assignment modes for `monitoring_profile_assignment`.
pub const ASSIGNMENT_MODES: &[&str] = &["include", "exclude", "override"];

/// Default assignment mode for migrated/omitted assignments.
pub const DEFAULT_ASSIGNMENT_MODE: &str = "include";

/// One effective profile item for a host: the assignment that selected the
/// profile, the profile identity, and the exporter defaults plus item overrides.
#[derive(Debug, Clone)]
pub struct ProfileAssignment {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub profile_slug: String,
    pub profile_name: String,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub weight: i32,
    pub mode: String,
    pub priority: i32,
    pub enabled: bool,
    pub profile_enabled: bool,
    pub exporter_enabled: bool,
    pub target: Option<String>,
    pub exporter_id: Uuid,
    pub exporter_name: String,
    pub exporter_slug: String,
    pub item_id: Uuid,
    pub default_job: String,
    pub default_scheme: String,
    pub default_port: Option<i32>,
    pub default_metrics_path: String,
    pub default_target_source: String,
    pub item_job: Option<String>,
    pub item_scheme: Option<String>,
    pub item_port: Option<i32>,
    pub item_metrics_path: Option<String>,
    pub item_enabled: bool,
    pub item_sort_order: i32,
    pub exporter_labels: HashMap<String, String>,
    pub item_labels: HashMap<String, String>,
    /// Rule that selected this profile, `None` for a manual assignment row.
    ///
    /// A rule-derived row is never written to
    /// `monitoring_profile_assignment`: this source plus the `rule` scope
    /// vocabulary is its provenance, and it is the only thing that makes the
    /// effective assignment set explainable.
    pub source: Option<Box<RuleSource>>,
}

impl ProfileAssignment {
    /// Effective job name for this item (`item_job` if set, otherwise `default_job`).
    #[must_use]
    pub fn effective_job(&self) -> String {
        self.item_job
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.default_job.clone())
    }

    /// Exporter labels first, then item labels on top.
    #[must_use]
    pub fn merged_labels(&self) -> HashMap<String, String> {
        let mut labels = self.exporter_labels.clone();
        labels.extend(self.item_labels.clone());
        labels
    }

    /// Effective scrape configuration for this item: item overrides win over
    /// the exporter defaults, and the assignment target applies to every item.
    #[must_use]
    pub fn to_scrape(&self) -> MonitoringScrapeConfig {
        let port = self.item_port.or(self.default_port);
        let port = port.and_then(|value| u16::try_from(value).ok());
        MonitoringScrapeConfig {
            name: Some(self.profile_name.clone()),
            enabled: Some(true),
            target: self.target.clone(),
            target_source: Some(self.default_target_source.clone()),
            job: self
                .item_job
                .clone()
                .or_else(|| Some(self.default_job.clone())),
            scheme: self
                .item_scheme
                .clone()
                .or_else(|| Some(self.default_scheme.clone())),
            metrics_path: self
                .item_metrics_path
                .clone()
                .or_else(|| Some(self.default_metrics_path.clone())),
            port,
            labels: self.merged_labels(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MetricQueryRecord {
    pub metric_query_id: Uuid,
    pub descriptor: MonitoringMetricDescriptor,
    pub show_in_inspector: bool,
}

#[derive(Debug, Clone)]
pub struct QuerySourceAssignment {
    pub id: Uuid,
    pub source: MonitoringQuerySourceConfig,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub weight: i32,
}

/// A scope-resolved alert source, reusing `MonitoringQuerySourceConfig` for the
/// connection parameters (URL/credential/timeout/options) since alert sources
/// share the same SSRF-pinned, bearer-auth query path as metric query sources.
#[derive(Debug, Clone)]
pub struct AlertSourceAssignment {
    pub id: Uuid,
    pub source: MonitoringQuerySourceConfig,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub weight: i32,
}

#[derive(Debug, Clone)]
pub struct MetricSetAssignment {
    pub id: Uuid,
    pub metric_set_id: Uuid,
    pub scope_type: String,
    pub scope_id: Option<Uuid>,
    pub weight: i32,
}

#[derive(Debug, Clone)]
pub struct MetricSetItem {
    pub metric_query_id: Uuid,
    pub descriptor: MonitoringMetricDescriptor,
    pub show_in_inspector: bool,
    /// Exporter that owns the underlying metric query, when it has one.
    ///
    /// The read model uses this to keep canonical availability selection tied
    /// to the exporters actually applied to a host: a metric-set or
    /// default-list descriptor whose exporter is not scraped must not win
    /// `semantic = 'availability'` over an applied exporter's descriptor.
    /// `None` for exporter-less queries (for example the Zabbix bundle).
    pub exporter_id: Option<Uuid>,
}

/// Resolved override row used by the descriptor merge step.
///
/// Identical in shape to the persisted record, minus row-management metadata,
/// so the descriptor merge step in the read model does not depend on the
/// CRUD record type.
#[derive(Debug, Clone, Default)]
pub struct HostOverrideResolved {
    pub label_override: Option<String>,
    pub unit_override: Option<String>,
    pub options_override: Option<Value>,
}

/// Batch-fetch enabled host overrides for a set of hosts, keyed by
/// `(host_id, metric_query_id)`. Disabled rows are skipped.
pub async fn fetch_host_overrides_for_hosts<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    host_ids: &[Uuid],
) -> Result<HashMap<(Uuid, Uuid), HostOverrideResolved>, AppError> {
    if host_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"
        SELECT metric_query_id, host_id, label_override, unit_override, options_override
        FROM monitoring_metric_query_host_override
        WHERE enabled = true AND host_id = ANY($1::uuid[])
        "#,
    )
    .bind(host_ids)
    .fetch_all(pool)
    .await
    .map_err(classify_sqlx_error_owned)?;

    let mut by_pair = HashMap::with_capacity(rows.len());
    for row in &rows {
        let host_id: Uuid = row.try_get("host_id").map_err(classify_sqlx_error_owned)?;
        let metric_query_id: Uuid = row
            .try_get("metric_query_id")
            .map_err(classify_sqlx_error_owned)?;
        by_pair.insert(
            (host_id, metric_query_id),
            HostOverrideResolved {
                label_override: row.try_get("label_override").ok(),
                unit_override: row.try_get("unit_override").ok(),
                options_override: row
                    .try_get::<Option<Value>, _>("options_override")
                    .ok()
                    .flatten(),
            },
        );
    }
    Ok(by_pair)
}

// ===========================================================================
// Service-discovery enrichment queries
//
// These power the `/service-discovery` host enrichment path in `monitoring.rs`.
// They resolve the *effective* exporter / query-source / metric-set
// configuration for a set of discovered hosts, scoped by host/site/tenant/role.
// ===========================================================================

/// Pre-collected scope ids for a batch of discovered hosts, used to resolve
/// scope-typed assignments in a single query without leaking the host type into
/// the persistence layer.
#[derive(Clone, Copy)]
pub struct HostScopeIds<'a> {
    pub host_ids: &'a [Uuid],
    pub site_ids: &'a [Uuid],
    pub tenant_ids: &'a [Uuid],
    pub role_ids: &'a [Uuid],
}

/// Project a JSON labels object onto the flat `String -> String` map the read
/// model resolves, dropping any non-scalar values.
///
/// Shared with the impact preview so an unsaved draft renders exactly the
/// labels a saved assignment renders.
pub fn labels_from_value(value: Option<Value>) -> HashMap<String, String> {
    let Some(Value::Object(map)) = value else {
        return HashMap::new();
    };
    map.into_iter()
        .filter_map(|(key, value)| {
            let value = match value {
                Value::String(value) => value,
                Value::Number(value) => value.to_string(),
                Value::Bool(value) => value.to_string(),
                _ => return None,
            };
            Some((key, value))
        })
        .collect()
}

/// Shallow-merge `override_value` over `base`, keeping `base` keys not present
/// in the override. Non-object inputs are treated as empty objects.
fn merge_json_objects(base: Value, override_value: Value) -> Value {
    let mut merged = match base {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    if let Value::Object(map) = override_value {
        for (key, value) in map {
            merged.insert(key, value);
        }
    }
    Value::Object(merged)
}

fn timeout_from_database(timeout_ms: i32) -> Option<u64> {
    u64::try_from(timeout_ms).ok()
}

fn push_grouped<T>(groups: &mut HashMap<Uuid, Vec<T>>, group_id: Uuid, item: T) {
    groups.entry(group_id).or_default().push(item);
}

fn resolve_global_query_sources(
    sources: impl IntoIterator<Item = MonitoringQuerySourceConfig>,
) -> Vec<MonitoringQuerySourceConfig> {
    // The query orders candidates by ascending weight/id, so later candidates
    // deliberately replace earlier ones of the same source type.
    let mut seen_source_types = HashSet::new();
    let mut sources = sources.into_iter().collect::<Vec<_>>();
    sources.reverse();
    sources.retain(|source| seen_source_types.insert(source.source_type.to_ascii_lowercase()));
    sources
}

struct MetricSetItemPresentation {
    label: Option<String>,
    unit: Option<String>,
    show_in_list: bool,
}

fn resolve_metric_set_item_presentation(
    label_override: Option<String>,
    default_label: Option<String>,
    unit_override: Option<String>,
    default_unit: Option<String>,
    item_show_in_list: bool,
    default_show_in_list: bool,
) -> MetricSetItemPresentation {
    MetricSetItemPresentation {
        label: label_override.or(default_label),
        unit: unit_override.or(default_unit),
        show_in_list: item_show_in_list || default_show_in_list,
    }
}

/// Resolve all enabled profile items that apply to the given connection target
/// scopes, including the items selected by enabled target rules. Assignment,
/// profile, item and exporter must all be enabled; only
/// `monitoring_profile_assignment -> monitoring_profile ->
/// monitoring_profile_item -> monitoring_exporter` and
/// `monitoring_target_rule -> monitoring_target_rule_profile -> ...` are read.
pub async fn fetch_profile_assignments_for_hosts(
    connection: &mut PgConnection,
    scopes: HostScopeIds<'_>,
) -> Result<Vec<ProfileAssignment>, AppError> {
    fetch_profile_assignments(connection, scopes, true).await
}

/// Resolve every profile item that applies to the given connection target
/// scopes, including disabled assignments, profiles, items and exporters, and
/// every target-rule source including disabled rules.
///
/// The coverage preview needs the disabled rows to distinguish "no assignment
/// applies" from "an assignment applies but is disabled".
pub async fn fetch_profile_assignment_candidates_for_hosts(
    connection: &mut PgConnection,
    scopes: HostScopeIds<'_>,
) -> Result<Vec<ProfileAssignment>, AppError> {
    fetch_profile_assignments(connection, scopes, false).await
}

/// One batch resolution of manual assignments plus target-rule sources.
///
/// Both queries run on the caller's connection, so the effective selection a
/// request makes is a single snapshot; nothing here is resolved per host.
async fn fetch_profile_assignments(
    connection: &mut PgConnection,
    scopes: HostScopeIds<'_>,
    only_enabled: bool,
) -> Result<Vec<ProfileAssignment>, AppError> {
    let mut assignments =
        fetch_manual_profile_assignments(&mut *connection, scopes, only_enabled).await?;
    assignments
        .extend(fetch_target_rule_profile_assignments(&mut *connection, only_enabled).await?);
    Ok(assignments)
}

async fn fetch_manual_profile_assignments(
    connection: &mut PgConnection,
    scopes: HostScopeIds<'_>,
    only_enabled: bool,
) -> Result<Vec<ProfileAssignment>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT
            a.id,
            p.id AS profile_id,
            p.slug AS profile_slug,
            p.name AS profile_name,
            a.scope_type,
            a.scope_id,
            a.weight,
            a.mode,
            a.priority,
            a.enabled,
            p.enabled AS profile_enabled,
            a.target,
            i.exporter_id,
            i.id AS item_id,
            i.job AS item_job,
            i.scheme AS item_scheme,
            i.port AS item_port,
            i.metrics_path AS item_metrics_path,
            i.labels AS item_labels,
            i.enabled AS item_enabled,
            i.sort_order AS item_sort_order,
            e.name AS exporter_name,
            e.slug AS exporter_slug,
            e.enabled AS exporter_enabled,
            e.default_job,
            e.default_scheme,
            e.default_port,
            e.default_metrics_path,
            e.default_target_source,
            e.labels AS exporter_labels,
            NULL::jsonb AS rule_match,
            NULL::uuid AS rule_id
        FROM monitoring_profile_assignment a
        JOIN monitoring_profile p ON p.id = a.profile_id
        JOIN monitoring_profile_item i ON i.profile_id = p.id
        JOIN monitoring_exporter e ON e.id = i.exporter_id
        WHERE (
            NOT $5
            OR (a.enabled = true AND p.enabled = true AND i.enabled = true AND e.enabled = true)
          )
          AND (
            (a.scope_type = 'global' AND a.scope_id IS NULL)
            OR (a.scope_type IN ('connection_target', 'device', 'virtual_machine', 'vm', 'service', 'ip_address') AND a.scope_id = ANY($1::uuid[]))
            OR (a.scope_type = 'site' AND a.scope_id = ANY($2::uuid[]))
            OR (a.scope_type = 'tenant' AND a.scope_id = ANY($3::uuid[]))
            OR (a.scope_type = 'role' AND a.scope_id = ANY($4::uuid[]))
          )
        "#,
    )
    .bind(scopes.host_ids)
    .bind(scopes.site_ids)
    .bind(scopes.tenant_ids)
    .bind(scopes.role_ids)
    .bind(only_enabled)
    .fetch_all(connection)
    .await
    .map_err(AppError::DatabaseSource)?;

    rows.iter().map(profile_assignment_from_row).collect()
}

/// Map one uniform profile-assignment projection row.
///
/// Both sources — manual assignment and target rule — project the same columns,
/// so there is exactly one row reader. The rule-only columns are `NULL` for a
/// manual row, which is what distinguishes the two in the domain value.
fn profile_assignment_from_row(row: &PgRow) -> Result<ProfileAssignment, AppError> {
    let rule_id: Option<Uuid> = row.try_get("rule_id").map_err(AppError::DatabaseSource)?;
    let rule_match: Option<Value> = row
        .try_get("rule_match")
        .map_err(AppError::DatabaseSource)?;
    let source = match (rule_id, rule_match) {
        (None, None) => None,
        (Some(rule_id), Some(rule_match)) => Some(Box::new(RuleSource {
            rule_id,
            match_: TargetRuleMatch::parse(&rule_match)?,
        })),
        _ => {
            return Err(AppError::Internal(
                "Monitoring target rule source projection is incomplete".to_string(),
            ));
        }
    };
    Ok(ProfileAssignment {
        id: row.try_get("id").map_err(AppError::DatabaseSource)?,
        profile_id: row
            .try_get("profile_id")
            .map_err(AppError::DatabaseSource)?,
        profile_slug: row
            .try_get("profile_slug")
            .map_err(AppError::DatabaseSource)?,
        profile_name: row
            .try_get("profile_name")
            .map_err(AppError::DatabaseSource)?,
        scope_type: row
            .try_get("scope_type")
            .map_err(AppError::DatabaseSource)?,
        scope_id: row.try_get("scope_id").ok(),
        weight: row.try_get("weight").map_err(AppError::DatabaseSource)?,
        mode: row
            .try_get::<String, _>("mode")
            .unwrap_or_else(|_| DEFAULT_ASSIGNMENT_MODE.to_string()),
        priority: row.try_get::<i32, _>("priority").unwrap_or(0),
        enabled: row.try_get("enabled").map_err(AppError::DatabaseSource)?,
        profile_enabled: row
            .try_get("profile_enabled")
            .map_err(AppError::DatabaseSource)?,
        exporter_enabled: row
            .try_get("exporter_enabled")
            .map_err(AppError::DatabaseSource)?,
        target: row.try_get("target").ok(),
        exporter_id: row
            .try_get("exporter_id")
            .map_err(AppError::DatabaseSource)?,
        exporter_name: row
            .try_get("exporter_name")
            .map_err(AppError::DatabaseSource)?,
        exporter_slug: row
            .try_get("exporter_slug")
            .map_err(AppError::DatabaseSource)?,
        item_id: row.try_get("item_id").map_err(AppError::DatabaseSource)?,
        default_job: row
            .try_get("default_job")
            .map_err(AppError::DatabaseSource)?,
        default_scheme: row
            .try_get("default_scheme")
            .map_err(AppError::DatabaseSource)?,
        default_port: row.try_get("default_port").ok(),
        default_metrics_path: row
            .try_get("default_metrics_path")
            .map_err(AppError::DatabaseSource)?,
        default_target_source: row
            .try_get("default_target_source")
            .map_err(AppError::DatabaseSource)?,
        item_job: row.try_get("item_job").ok(),
        item_scheme: row.try_get("item_scheme").ok(),
        item_port: row.try_get("item_port").ok(),
        item_metrics_path: row.try_get("item_metrics_path").ok(),
        item_enabled: row
            .try_get("item_enabled")
            .map_err(AppError::DatabaseSource)?,
        item_sort_order: row
            .try_get("item_sort_order")
            .map_err(AppError::DatabaseSource)?,
        exporter_labels: labels_from_value(row.try_get("exporter_labels").ok()),
        item_labels: labels_from_value(row.try_get("item_labels").ok()),
        source,
    })
}

/// The `LIMIT` that proves whether the rule-source budget was exceeded:
/// `MAX + 1` rows requested, so an overflow is observed rather than inferred.
fn rule_source_row_limit() -> Result<i64, AppError> {
    i64::try_from(MONITORING_TARGET_RULE_SOURCE_MAX + 1).map_err(|_| {
        AppError::Internal(
            "Monitoring target rule source budget does not fit a row limit".to_string(),
        )
    })
}

/// Resolve the profile items selected by target rules.
///
/// The projection is the same shape as a manual assignment, with `id` carrying
/// the `monitoring_target_rule_profile` child identity, the internal `rule`
/// scope vocabulary and the rule's own match/enabled state. Nothing is written
/// to the manual assignment table.
///
/// The read is materialized in full or refused: `MONITORING_TARGET_RULE_SOURCE_MAX`
/// joined rows is the budget, `MAX + 1` is requested, and an overflow fails the
/// whole read instead of returning a truncated rule set.
async fn fetch_target_rule_profile_assignments(
    connection: &mut PgConnection,
    only_enabled: bool,
) -> Result<Vec<ProfileAssignment>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT
            rp.id AS id,
            p.id AS profile_id,
            p.slug AS profile_slug,
            p.name AS profile_name,
            'rule'::text AS scope_type,
            r.id AS scope_id,
            rp.sort_order AS weight,
            'include'::text AS mode,
            0::integer AS priority,
            r.enabled AS enabled,
            p.enabled AS profile_enabled,
            NULL::text AS target,
            i.exporter_id,
            i.id AS item_id,
            i.job AS item_job,
            i.scheme AS item_scheme,
            i.port AS item_port,
            i.metrics_path AS item_metrics_path,
            i.labels AS item_labels,
            i.enabled AS item_enabled,
            i.sort_order AS item_sort_order,
            e.name AS exporter_name,
            e.slug AS exporter_slug,
            e.enabled AS exporter_enabled,
            e.default_job,
            e.default_scheme,
            e.default_port,
            e.default_metrics_path,
            e.default_target_source,
            e.labels AS exporter_labels,
            r.match AS rule_match,
            r.id AS rule_id
        FROM monitoring_target_rule r
        JOIN monitoring_target_rule_profile rp ON rp.rule_id = r.id
        JOIN monitoring_profile p ON p.id = rp.profile_id
        JOIN monitoring_profile_item i ON i.profile_id = p.id
        JOIN monitoring_exporter e ON e.id = i.exporter_id
        WHERE (
            NOT $1
            OR (r.enabled = true AND p.enabled = true AND i.enabled = true AND e.enabled = true)
          )
        ORDER BY r.id, rp.sort_order, rp.id, i.sort_order, i.id
        LIMIT $2
        "#,
    )
    .bind(only_enabled)
    .bind(rule_source_row_limit()?)
    .fetch_all(connection)
    .await
    .map_err(AppError::DatabaseSource)?;

    if rows.len() > MONITORING_TARGET_RULE_SOURCE_MAX {
        return Err(AppError::Validation(
            "monitoring target rule resolution budget exceeded".to_string(),
        ));
    }
    rows.iter().map(profile_assignment_from_row).collect()
}

/// Resolve enabled metric queries for the given exporters, grouped by exporter id.
pub async fn fetch_metric_queries_for_exporters<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    exporter_ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<MetricQueryRecord>>, AppError> {
    if exporter_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"
        SELECT id, exporter_id, source_type, query_type, value_type, widget_type,
               name, label, query, unit, description, default_show_in_inspector,
               default_show_in_list, sort_order, options, category, semantic
        FROM monitoring_metric_query
        WHERE enabled = true
          AND exporter_id = ANY($1::uuid[])
        ORDER BY exporter_id, sort_order, name
        "#,
    )
    .bind(exporter_ids)
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    let mut by_exporter = HashMap::<Uuid, Vec<MetricQueryRecord>>::new();
    for row in rows {
        let exporter_id = row
            .try_get::<Uuid, _>("exporter_id")
            .map_err(AppError::DatabaseSource)?;
        let metric_query_id: Uuid = row.try_get("id").map_err(AppError::DatabaseSource)?;
        push_grouped(
            &mut by_exporter,
            exporter_id,
            MetricQueryRecord {
                metric_query_id,
                descriptor: MonitoringMetricDescriptor {
                    name: row.try_get("name").map_err(AppError::DatabaseSource)?,
                    label: row.try_get("label").ok(),
                    query: row.try_get("query").map_err(AppError::DatabaseSource)?,
                    unit: row.try_get("unit").ok(),
                    value_type: row.try_get("value_type").ok(),
                    widget_type: row.try_get("widget_type").ok(),
                    description: row.try_get("description").ok(),
                    source_type: row.try_get("source_type").ok(),
                    query_type: row.try_get("query_type").ok(),
                    options: row
                        .try_get("options")
                        .unwrap_or_else(|_| Value::Object(Default::default())),
                    // Exporter metric queries have no per-set override; the
                    // metric-level default is the resolved list flag and the
                    // render hint defaults to `auto`.
                    show_in_list: row
                        .try_get("default_show_in_list")
                        .map_err(AppError::DatabaseSource)?,
                    list_render: "auto".to_string(),
                    metric_query_id: Some(metric_query_id),
                    category: row.try_get("category").ok(),
                    semantic: row.try_get("semantic").ok(),
                },
                show_in_inspector: row
                    .try_get("default_show_in_inspector")
                    .map_err(AppError::DatabaseSource)?,
            },
        );
    }
    Ok(by_exporter)
}

/// Resolve all enabled metric descriptors regardless of exporter (global view).
pub async fn fetch_enabled_metric_descriptors(
    pool: &PgPool,
) -> Result<Vec<MonitoringMetricDescriptor>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT name, label, query, unit, value_type, widget_type, description, source_type, query_type,
               default_show_in_list, options, category, semantic
        FROM monitoring_metric_query
        WHERE enabled = true
        ORDER BY sort_order, name
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    rows.into_iter()
        .map(|row| {
            Ok(MonitoringMetricDescriptor {
                name: row.try_get("name").map_err(AppError::DatabaseSource)?,
                label: row.try_get("label").ok(),
                query: row.try_get("query").map_err(AppError::DatabaseSource)?,
                unit: row.try_get("unit").ok(),
                value_type: row.try_get("value_type").ok(),
                widget_type: row.try_get("widget_type").ok(),
                description: row.try_get("description").ok(),
                source_type: row.try_get("source_type").ok(),
                query_type: row.try_get("query_type").ok(),
                options: row
                    .try_get("options")
                    .unwrap_or_else(|_| Value::Object(Default::default())),
                show_in_list: row
                    .try_get("default_show_in_list")
                    .map_err(AppError::DatabaseSource)?,
                list_render: "auto".to_string(),
                // Global-view exporter does not surface the metric_query_id
                // join key; consumers of this path do not need per-host
                // override matching.
                metric_query_id: None,
                category: row.try_get("category").ok(),
                semantic: row.try_get("semantic").ok(),
            })
        })
        .collect()
}

/// Resolve the globally-scoped query sources (one per `source_type`).
pub async fn fetch_global_query_sources(
    pool: &PgPool,
) -> Result<Vec<MonitoringQuerySourceConfig>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT
            s.id AS query_source_id,
            s.name,
            s.source_type,
            s.query_url,
            credential_binding.secret_id AS credential_secret_id,
            s.timeout_ms,
            s.options AS source_options,
            a.options AS assignment_options
        FROM monitoring_query_source_assignment a
        JOIN monitoring_query_source s ON s.id = a.query_source_id
        LEFT JOIN secret_usage_binding credential_binding
          ON credential_binding.consumer_type = 'monitoring_query_source'
         AND credential_binding.consumer_id = s.id
         AND credential_binding.field_key = 'bearer_token'
        WHERE a.enabled = true
          AND s.enabled = true
          AND a.scope_type = 'global'
          AND a.scope_id IS NULL
        ORDER BY a.weight, a.id
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    let sources = rows
        .into_iter()
        .map(|row| {
            let timeout_ms = row
                .try_get::<i32, _>("timeout_ms")
                .map_err(AppError::DatabaseSource)?;
            let source_type = row
                .try_get::<String, _>("source_type")
                .map_err(AppError::DatabaseSource)?;
            Ok(MonitoringQuerySourceConfig {
                query_source_id: Some(
                    row.try_get("query_source_id")
                        .map_err(AppError::DatabaseSource)?,
                ),
                name: row.try_get("name").ok(),
                source_type,
                query_url: row.try_get("query_url").ok(),
                // Only SQL NULL represents an intentionally unbound source.
                // Do not turn a joined-column/schema decoding failure into an
                // unauthenticated query request.
                credential_secret_id: row
                    .try_get::<Option<Uuid>, _>("credential_secret_id")
                    .map_err(AppError::DatabaseSource)?,
                timeout_ms: timeout_from_database(timeout_ms),
                options: merge_json_objects(
                    row.try_get("source_options").unwrap_or(Value::Null),
                    row.try_get("assignment_options").unwrap_or(Value::Null),
                ),
            })
        })
        .collect::<Result<Vec<_>, AppError>>()?;

    Ok(resolve_global_query_sources(sources))
}

/// Resolve all enabled query-source assignments that apply to the given connection target scopes.
pub async fn fetch_query_source_assignments_for_hosts<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    scopes: HostScopeIds<'_>,
) -> Result<Vec<QuerySourceAssignment>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT
            a.id,
            a.scope_type,
            a.scope_id,
            a.weight,
            s.id AS query_source_id,
            s.name,
            s.source_type,
            s.query_url,
            credential_binding.secret_id AS credential_secret_id,
            s.timeout_ms,
            s.options AS source_options,
            a.options AS assignment_options
        FROM monitoring_query_source_assignment a
        JOIN monitoring_query_source s ON s.id = a.query_source_id
        LEFT JOIN secret_usage_binding credential_binding
          ON credential_binding.consumer_type = 'monitoring_query_source'
         AND credential_binding.consumer_id = s.id
         AND credential_binding.field_key = 'bearer_token'
        WHERE a.enabled = true
          AND s.enabled = true
          AND (
            (a.scope_type = 'global' AND a.scope_id IS NULL)
            OR (a.scope_type IN ('connection_target', 'device', 'virtual_machine', 'vm', 'service', 'ip_address') AND a.scope_id = ANY($1::uuid[]))
            OR (a.scope_type = 'site' AND a.scope_id = ANY($2::uuid[]))
            OR (a.scope_type = 'tenant' AND a.scope_id = ANY($3::uuid[]))
            OR (a.scope_type = 'role' AND a.scope_id = ANY($4::uuid[]))
          )
        "#,
    )
    .bind(scopes.host_ids)
    .bind(scopes.site_ids)
    .bind(scopes.tenant_ids)
    .bind(scopes.role_ids)
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    rows.into_iter()
        .map(|row| {
            let timeout_ms = row
                .try_get::<i32, _>("timeout_ms")
                .map_err(AppError::DatabaseSource)?;
            Ok(QuerySourceAssignment {
                id: row.try_get("id").map_err(AppError::DatabaseSource)?,
                source: MonitoringQuerySourceConfig {
                    query_source_id: Some(
                        row.try_get("query_source_id")
                            .map_err(AppError::DatabaseSource)?,
                    ),
                    name: row.try_get("name").ok(),
                    source_type: row
                        .try_get("source_type")
                        .map_err(AppError::DatabaseSource)?,
                    query_url: row.try_get("query_url").ok(),
                    // Only SQL NULL represents an intentionally unbound source.
                    // Do not turn a joined-column/schema decoding failure into an
                    // unauthenticated query request.
                    credential_secret_id: row
                        .try_get::<Option<Uuid>, _>("credential_secret_id")
                        .map_err(AppError::DatabaseSource)?,
                    timeout_ms: timeout_from_database(timeout_ms),
                    options: merge_json_objects(
                        row.try_get("source_options").unwrap_or(Value::Null),
                        row.try_get("assignment_options").unwrap_or(Value::Null),
                    ),
                },
                scope_type: row
                    .try_get("scope_type")
                    .map_err(AppError::DatabaseSource)?,
                scope_id: row.try_get("scope_id").ok(),
                weight: row.try_get("weight").map_err(AppError::DatabaseSource)?,
            })
        })
        .collect()
}

/// Resolve all enabled alert-source assignments that apply to the given connection target scopes.
///
/// The alert-source assignment table carries no per-assignment `options`
/// (it mirrors `monitoring_metric_set_assignment`), so the resolved source
/// `options` come solely from the alert source row.
pub async fn fetch_alert_source_assignments_for_hosts(
    pool: &PgPool,
    scopes: HostScopeIds<'_>,
) -> Result<Vec<AlertSourceAssignment>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT
            a.id,
            a.scope_type,
            a.scope_id,
            a.weight,
            s.name,
            s.source_type,
            CASE WHEN s.source_type = 'zabbix' THEN mapping.query_url ELSE s.query_url END AS query_url,
            s.query_source_id,
            credential_binding.secret_id AS credential_secret_id,
            s.timeout_ms,
            CASE WHEN s.source_type = 'zabbix' THEN mapping.options ELSE s.options END AS source_options
        FROM monitoring_alert_source_assignment a
        JOIN monitoring_alert_source s ON s.id = a.alert_source_id
        LEFT JOIN monitoring_query_source mapping
          ON mapping.id = s.query_source_id
         AND mapping.source_type = 'zabbix'
         AND mapping.enabled = true
        LEFT JOIN secret_usage_binding credential_binding
          ON credential_binding.consumer_type = 'monitoring_alert_source'
         AND credential_binding.consumer_id = s.id
         AND credential_binding.field_key = 'bearer_token'
        WHERE a.enabled = true
          AND s.enabled = true
          AND (
            (a.scope_type = 'global' AND a.scope_id IS NULL)
            OR (a.scope_type IN ('connection_target', 'device', 'virtual_machine', 'vm', 'service', 'ip_address') AND a.scope_id = ANY($1::uuid[]))
            OR (a.scope_type = 'site' AND a.scope_id = ANY($2::uuid[]))
            OR (a.scope_type = 'tenant' AND a.scope_id = ANY($3::uuid[]))
            OR (a.scope_type = 'role' AND a.scope_id = ANY($4::uuid[]))
          )
        "#,
    )
    .bind(scopes.host_ids)
    .bind(scopes.site_ids)
    .bind(scopes.tenant_ids)
    .bind(scopes.role_ids)
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    rows.into_iter()
        .map(|row| {
            let timeout_ms = row
                .try_get::<i32, _>("timeout_ms")
                .map_err(AppError::DatabaseSource)?;
            Ok(AlertSourceAssignment {
                id: row.try_get("id").map_err(AppError::DatabaseSource)?,
                source: MonitoringQuerySourceConfig {
                    query_source_id: row
                        .try_get("query_source_id")
                        .map_err(AppError::DatabaseSource)?,
                    name: row.try_get("name").ok(),
                    source_type: row
                        .try_get("source_type")
                        .map_err(AppError::DatabaseSource)?,
                    query_url: row.try_get("query_url").ok(),
                    // Only SQL NULL represents an intentionally unbound source.
                    // Do not turn a joined-column/schema decoding failure into an
                    // unauthenticated alert request.
                    credential_secret_id: row
                        .try_get::<Option<Uuid>, _>("credential_secret_id")
                        .map_err(AppError::DatabaseSource)?,
                    timeout_ms: timeout_from_database(timeout_ms),
                    options: row
                        .try_get("source_options")
                        .unwrap_or(Value::Object(serde_json::Map::new())),
                },
                scope_type: row
                    .try_get("scope_type")
                    .map_err(AppError::DatabaseSource)?,
                scope_id: row.try_get("scope_id").ok(),
                weight: row.try_get("weight").map_err(AppError::DatabaseSource)?,
            })
        })
        .collect()
}

/// Resolve all enabled metric-set assignments that apply to the given connection target scopes.
pub async fn fetch_metric_set_assignments_for_hosts<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    scopes: HostScopeIds<'_>,
) -> Result<Vec<MetricSetAssignment>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT a.id, a.metric_set_id, a.scope_type, a.scope_id, a.weight
        FROM monitoring_metric_set_assignment a
        JOIN monitoring_metric_set s ON s.id = a.metric_set_id
        WHERE a.enabled = true
          AND s.enabled = true
          AND (
            (a.scope_type = 'global' AND a.scope_id IS NULL)
            OR (a.scope_type IN ('connection_target', 'device', 'virtual_machine', 'vm', 'service', 'ip_address') AND a.scope_id = ANY($1::uuid[]))
            OR (a.scope_type = 'site' AND a.scope_id = ANY($2::uuid[]))
            OR (a.scope_type = 'tenant' AND a.scope_id = ANY($3::uuid[]))
            OR (a.scope_type = 'role' AND a.scope_id = ANY($4::uuid[]))
          )
        "#,
    )
    .bind(scopes.host_ids)
    .bind(scopes.site_ids)
    .bind(scopes.tenant_ids)
    .bind(scopes.role_ids)
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    rows.into_iter()
        .map(|row| {
            Ok(MetricSetAssignment {
                id: row.try_get("id").map_err(AppError::DatabaseSource)?,
                metric_set_id: row
                    .try_get("metric_set_id")
                    .map_err(AppError::DatabaseSource)?,
                scope_type: row
                    .try_get("scope_type")
                    .map_err(AppError::DatabaseSource)?,
                scope_id: row.try_get("scope_id").ok(),
                weight: row.try_get("weight").map_err(AppError::DatabaseSource)?,
            })
        })
        .collect()
}

/// Resolve the enabled items of the given metric sets, grouped by metric-set id.
pub async fn fetch_metric_set_items<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
    metric_set_ids: &[Uuid],
) -> Result<HashMap<Uuid, Vec<MetricSetItem>>, AppError> {
    if metric_set_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query(
        r#"
        SELECT
            i.metric_set_id,
            i.metric_query_id,
            i.show_in_inspector,
            i.show_in_list AS item_show_in_list,
            q.default_show_in_list,
            i.list_render,
            i.sort_order,
            i.label_override,
            q.label AS default_label,
            i.unit_override,
            q.unit AS default_unit,
            q.value_type,
            q.widget_type,
            q.name,
            q.query,
            q.description,
            q.source_type,
            q.query_type,
            q.options,
            q.category,
            q.semantic,
            q.exporter_id
        FROM monitoring_metric_set_item i
        JOIN monitoring_metric_query q ON q.id = i.metric_query_id
        WHERE q.enabled = true
          AND i.metric_set_id = ANY($1::uuid[])
        ORDER BY i.metric_set_id, i.sort_order, q.name
        "#,
    )
    .bind(metric_set_ids)
    .fetch_all(pool)
    .await
    .map_err(AppError::DatabaseSource)?;

    let mut by_set = HashMap::<Uuid, Vec<MetricSetItem>>::new();
    for row in rows {
        let metric_set_id = row
            .try_get::<Uuid, _>("metric_set_id")
            .map_err(AppError::DatabaseSource)?;
        let metric_query_id: Uuid = row
            .try_get("metric_query_id")
            .map_err(AppError::DatabaseSource)?;
        let presentation = resolve_metric_set_item_presentation(
            row.try_get("label_override").ok(),
            row.try_get("default_label").ok(),
            row.try_get("unit_override").ok(),
            row.try_get("default_unit").ok(),
            row.try_get("item_show_in_list")
                .map_err(AppError::DatabaseSource)?,
            row.try_get("default_show_in_list")
                .map_err(AppError::DatabaseSource)?,
        );
        push_grouped(
            &mut by_set,
            metric_set_id,
            MetricSetItem {
                metric_query_id,
                descriptor: MonitoringMetricDescriptor {
                    name: row.try_get("name").map_err(AppError::DatabaseSource)?,
                    label: presentation.label,
                    query: row.try_get("query").map_err(AppError::DatabaseSource)?,
                    unit: presentation.unit,
                    value_type: row.try_get("value_type").ok(),
                    widget_type: row.try_get("widget_type").ok(),
                    description: row.try_get("description").ok(),
                    source_type: row.try_get("source_type").ok(),
                    query_type: row.try_get("query_type").ok(),
                    options: row
                        .try_get("options")
                        .unwrap_or_else(|_| Value::Object(Default::default())),
                    // Resolved list flag = set-item override OR metric default;
                    // render hint comes from the set item.
                    show_in_list: presentation.show_in_list,
                    list_render: row
                        .try_get("list_render")
                        .map_err(AppError::DatabaseSource)?,
                    metric_query_id: Some(metric_query_id),
                    category: row.try_get("category").ok(),
                    semantic: row.try_get("semantic").ok(),
                },
                show_in_inspector: row
                    .try_get("show_in_inspector")
                    .map_err(AppError::DatabaseSource)?,
                exporter_id: row.try_get("exporter_id").ok(),
            },
        );
    }
    Ok(by_set)
}

/// Fetch the set of enabled metric queries that opt into the default list view
/// (`default_show_in_list = true`). Used by the default-set fallback in
/// `enrich_hosts_with_monitoring` when a host has no explicit metric set.
pub async fn fetch_default_list_descriptors<'e>(
    pool: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
) -> Result<Vec<MetricSetItem>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT id, name, label, query, unit, value_type, widget_type, description,
               source_type, query_type, options, category, semantic, exporter_id
        FROM monitoring_metric_query
        WHERE enabled = true
          AND default_show_in_list = true
        ORDER BY sort_order, name
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(classify_sqlx_error_owned)?;

    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let metric_query_id: Uuid = row.try_get("id").map_err(classify_sqlx_error_owned)?;
        items.push(MetricSetItem {
            metric_query_id,
            descriptor: MonitoringMetricDescriptor {
                name: row.try_get("name").map_err(classify_sqlx_error_owned)?,
                label: row.try_get("label").ok(),
                query: row.try_get("query").map_err(classify_sqlx_error_owned)?,
                unit: row.try_get("unit").ok(),
                value_type: row.try_get("value_type").ok(),
                widget_type: row.try_get("widget_type").ok(),
                description: row.try_get("description").ok(),
                source_type: row.try_get("source_type").ok(),
                query_type: row.try_get("query_type").ok(),
                options: row
                    .try_get("options")
                    .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
                // Resolved from `default_show_in_list = true` (we filtered).
                show_in_list: true,
                list_render: "auto".to_string(),
                metric_query_id: Some(metric_query_id),
                category: row.try_get("category").ok(),
                semantic: row.try_get("semantic").ok(),
            },
            // Default fallback metrics never claim an inspector slot — the
            // inspector view stays explicitly assigned.
            show_in_inspector: false,
            exporter_id: row.try_get("exporter_id").ok(),
        });
    }

    Ok(items)
}

// ===========================================================================
// Target rule persistence
//
// The rule row and its ordered profile set are written together: one
// transaction, one profile-set replacement, no partial write. A rule with an
// empty profile set is refused, because it could never select a scrape.
// ===========================================================================

/// Stored target rule with its ordered profile set.
#[derive(Debug, Clone)]
pub struct TargetRuleRecord {
    pub id: Uuid,
    pub match_: TargetRuleMatch,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub profiles: Vec<TargetRuleProfileRecord>,
}

/// One `monitoring_target_rule_profile` association.
#[derive(Debug, Clone)]
pub struct TargetRuleProfileRecord {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub sort_order: i32,
}

/// Rules with their profile sets, ordered by creation; refuses budget overflow.
pub async fn list_target_rules(pool: &PgPool) -> Result<Vec<TargetRuleRecord>, AppError> {
    let rows = sqlx::query(TARGET_RULE_SELECT)
        .bind(rule_source_row_limit()?)
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    collect_target_rules(&rows)
}

/// One rule with its profile set, or `None` when the id does not exist.
pub async fn find_target_rule(
    pool: &PgPool,
    rule_id: Uuid,
) -> Result<Option<TargetRuleRecord>, AppError> {
    let rows = sqlx::query(TARGET_RULE_SELECT_BY_ID)
        .bind(rule_id)
        .bind(rule_source_row_limit()?)
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let mut records = collect_target_rules(&rows)?;
    Ok(records.pop())
}

/// Create a rule and its profile set in one transaction.
///
/// # Errors
///
/// [`AppError::Validation`] for an empty or duplicated profile set, or a
/// profile id that does not exist.
pub async fn create_target_rule(
    pool: &PgPool,
    match_: &TargetRuleMatch,
    enabled: bool,
    profile_ids: &[Uuid],
) -> Result<TargetRuleRecord, AppError> {
    let profile_ids = validated_profile_set(profile_ids)?;
    let mut transaction = pool.begin().await.map_err(classify_sqlx_error_owned)?;
    ensure_profiles_exist(&mut transaction, &profile_ids).await?;
    let rule_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_target_rule (match, enabled) VALUES ($1, $2) RETURNING id",
    )
    .bind(match_.to_json())
    .bind(enabled)
    .fetch_one(&mut *transaction)
    .await
    .map_err(classify_sqlx_error_owned)?;
    insert_rule_profiles(&mut transaction, rule_id, &profile_ids).await?;
    let record = load_target_rule(&mut transaction, rule_id).await?;
    transaction
        .commit()
        .await
        .map_err(classify_sqlx_error_owned)?;
    record
        .ok_or_else(|| AppError::Internal("Created monitoring target rule disappeared".to_string()))
}

/// Replace a rule's match, enabled state and profile set atomically.
///
/// # Errors
///
/// [`AppError::NotFound`] when the rule does not exist, and
/// [`AppError::Validation`] for an invalid profile set.
pub async fn replace_target_rule(
    pool: &PgPool,
    rule_id: Uuid,
    match_: &TargetRuleMatch,
    enabled: bool,
    profile_ids: &[Uuid],
) -> Result<TargetRuleRecord, AppError> {
    let profile_ids = validated_profile_set(profile_ids)?;
    let mut transaction = pool.begin().await.map_err(classify_sqlx_error_owned)?;
    let existing: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM monitoring_target_rule WHERE id = $1 FOR UPDATE")
            .bind(rule_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
    if existing.is_none() {
        return Err(AppError::NotFound(
            "Monitoring target rule not found".to_string(),
        ));
    }
    ensure_profiles_exist(&mut transaction, &profile_ids).await?;
    sqlx::query(
        "UPDATE monitoring_target_rule SET match = $2, enabled = $3, updated_at = now() WHERE id = $1",
    )
    .bind(rule_id)
    .bind(match_.to_json())
    .bind(enabled)
    .execute(&mut *transaction)
    .await
    .map_err(classify_sqlx_error_owned)?;
    sqlx::query("DELETE FROM monitoring_target_rule_profile WHERE rule_id = $1")
        .bind(rule_id)
        .execute(&mut *transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    insert_rule_profiles(&mut transaction, rule_id, &profile_ids).await?;
    let record = load_target_rule(&mut transaction, rule_id).await?;
    transaction
        .commit()
        .await
        .map_err(classify_sqlx_error_owned)?;
    record.ok_or_else(|| {
        AppError::Internal("Replaced monitoring target rule disappeared".to_string())
    })
}

/// Delete a rule; its child associations cascade.
///
/// # Errors
///
/// [`AppError::NotFound`] when the rule does not exist.
pub async fn delete_target_rule(pool: &PgPool, rule_id: Uuid) -> Result<(), AppError> {
    let deleted = sqlx::query("DELETE FROM monitoring_target_rule WHERE id = $1")
        .bind(rule_id)
        .execute(pool)
        .await
        .map_err(classify_sqlx_error_owned)?
        .rows_affected();
    if deleted == 0 {
        return Err(AppError::NotFound(
            "Monitoring target rule not found".to_string(),
        ));
    }
    Ok(())
}

const TARGET_RULE_SELECT: &str = r#"
    SELECT r.id, r.match, r.enabled, r.created_at, r.updated_at,
           rp.id AS child_id, rp.profile_id, rp.sort_order
    FROM monitoring_target_rule r
    LEFT JOIN monitoring_target_rule_profile rp ON rp.rule_id = r.id
    ORDER BY r.created_at, r.id, rp.sort_order, rp.id
    LIMIT $1
"#;

const TARGET_RULE_SELECT_BY_ID: &str = r#"
    SELECT r.id, r.match, r.enabled, r.created_at, r.updated_at,
           rp.id AS child_id, rp.profile_id, rp.sort_order
    FROM monitoring_target_rule r
    LEFT JOIN monitoring_target_rule_profile rp ON rp.rule_id = r.id
    WHERE r.id = $1
    ORDER BY rp.sort_order, rp.id
    LIMIT $2
"#;

pub fn validated_profile_set(profile_ids: &[Uuid]) -> Result<Vec<Uuid>, AppError> {
    if profile_ids.len() > MONITORING_TARGET_RULE_SOURCE_MAX {
        return Err(AppError::Validation(
            "monitoring target rule resolution budget exceeded".to_string(),
        ));
    }
    if profile_ids.is_empty() {
        return Err(AppError::Validation(
            "monitoring target rule requires at least one profile".to_string(),
        ));
    }
    let mut seen = HashSet::with_capacity(profile_ids.len());
    for profile_id in profile_ids {
        if !seen.insert(*profile_id) {
            return Err(AppError::Validation(
                "monitoring target rule profiles must be distinct".to_string(),
            ));
        }
    }
    Ok(profile_ids.to_vec())
}

/// Reject an unknown profile id before the insert, so the caller gets a
/// validation error instead of a foreign-key violation.
async fn ensure_profiles_exist(
    transaction: &mut Transaction<'_, Postgres>,
    profile_ids: &[Uuid],
) -> Result<(), AppError> {
    let found: i64 =
        sqlx::query_scalar("SELECT count(*) FROM monitoring_profile WHERE id = ANY($1::uuid[])")
            .bind(profile_ids)
            .fetch_one(&mut **transaction)
            .await
            .map_err(classify_sqlx_error_owned)?;
    if usize::try_from(found).ok() != Some(profile_ids.len()) {
        return Err(AppError::Validation(
            "monitoring target rule references an unknown profile".to_string(),
        ));
    }
    Ok(())
}

/// Insert the ordered profile set; `sort_order` is the request position.
async fn insert_rule_profiles(
    transaction: &mut Transaction<'_, Postgres>,
    rule_id: Uuid,
    profile_ids: &[Uuid],
) -> Result<(), AppError> {
    sqlx::query(
        r#"
        INSERT INTO monitoring_target_rule_profile (rule_id, profile_id, sort_order)
        SELECT $1, requested.profile_id, (requested.ordinality - 1)::integer
        FROM unnest($2::uuid[]) WITH ORDINALITY AS requested(profile_id, ordinality)
        "#,
    )
    .bind(rule_id)
    .bind(profile_ids)
    .execute(&mut **transaction)
    .await
    .map_err(classify_sqlx_error_owned)?;
    Ok(())
}

async fn load_target_rule(
    transaction: &mut Transaction<'_, Postgres>,
    rule_id: Uuid,
) -> Result<Option<TargetRuleRecord>, AppError> {
    let rows = sqlx::query(TARGET_RULE_SELECT_BY_ID)
        .bind(rule_id)
        .bind(rule_source_row_limit()?)
        .fetch_all(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let mut records = collect_target_rules(&rows)?;
    Ok(records.pop())
}

struct TargetRuleRow {
    id: Uuid,
    match_: TargetRuleMatch,
    enabled: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    child_id: Option<Uuid>,
    profile_id: Option<Uuid>,
    sort_order: Option<i32>,
}

fn target_rule_row(row: &PgRow) -> Result<TargetRuleRow, AppError> {
    Ok(TargetRuleRow {
        id: row.try_get("id").map_err(classify_sqlx_error_owned)?,
        match_: TargetRuleMatch::parse(
            &row.try_get::<Value, _>("match")
                .map_err(classify_sqlx_error_owned)?,
        )?,
        enabled: row.try_get("enabled").map_err(classify_sqlx_error_owned)?,
        created_at: row
            .try_get("created_at")
            .map_err(classify_sqlx_error_owned)?,
        updated_at: row
            .try_get("updated_at")
            .map_err(classify_sqlx_error_owned)?,
        child_id: row.try_get("child_id").ok(),
        profile_id: row.try_get("profile_id").ok(),
        sort_order: row.try_get("sort_order").ok(),
    })
}

/// Fold the left-joined rule/profile projection into one record per rule.
fn collect_target_rules(rows: &[PgRow]) -> Result<Vec<TargetRuleRecord>, AppError> {
    if rows.len() > MONITORING_TARGET_RULE_SOURCE_MAX {
        return Err(AppError::Validation(
            "monitoring target rule resolution budget exceeded".to_string(),
        ));
    }
    let mut records: Vec<TargetRuleRecord> = Vec::new();
    let mut current: Option<Uuid> = None;
    for row in rows {
        let row = target_rule_row(row)?;
        if current != Some(row.id) {
            current = Some(row.id);
            records.push(TargetRuleRecord {
                id: row.id,
                match_: row.match_.clone(),
                enabled: row.enabled,
                created_at: row.created_at,
                updated_at: row.updated_at,
                profiles: Vec::new(),
            });
        }
        let (Some(child_id), Some(profile_id), Some(sort_order)) =
            (row.child_id, row.profile_id, row.sort_order)
        else {
            continue;
        };
        let Some(record) = records.last_mut() else {
            return Err(AppError::Internal(
                "Monitoring target rule profile has no parent row".to_string(),
            ));
        };
        record.profiles.push(TargetRuleProfileRecord {
            id: child_id,
            profile_id,
            sort_order,
        });
    }
    Ok(records)
}

// ===========================================================================
// Portal search projection
//
// The portal search provider ranks monitoring configuration records by their
// human label. These queries are the only SQL the search path is allowed to use,
// and they are deliberately narrower than the list endpoints: the selected
// values are the record id and the approved identity text of the record (its
// name, and the profile slug / metric-query label where that is the name the
// operator sees). `query_url`, credential bindings, `options` payloads and raw
// query text are never selected, matched or used as a snippet value, so no
// search result can carry one.
//
// Each source selects its first `window` rows in the canonical record order and
// carries `count(*) OVER ()` as the source's own total: the window function is
// evaluated before `LIMIT`, so the count is the number of matching rows after
// this source's own filter and not the size of the returned page.
// ===========================================================================

/// One approved identity value of a monitoring record.
///
/// `field` is the stable column key and `label_key` its translation key. The
/// value is human identity only: never a credential, a URL or a provider
/// payload.
#[derive(Debug, Clone)]
pub struct MonitoringSearchField {
    pub field: &'static str,
    pub label_key: &'static str,
    pub value: String,
}

/// One monitoring record as the portal search sees it.
#[derive(Debug, Clone)]
pub struct MonitoringSearchRecord {
    pub id: Uuid,
    /// Display label; the record has no identity without it.
    pub label: String,
    /// Identity values the search matched and may quote as snippets.
    pub fields: Vec<MonitoringSearchField>,
}

/// One source page: ranked identity rows plus the source's own row count.
#[derive(Debug, Clone)]
pub struct MonitoringSearchPage {
    pub records: Vec<MonitoringSearchRecord>,
    pub total: i64,
}

/// One identity column of a search source.
#[derive(Debug, Clone, Copy)]
struct SearchColumn {
    /// Stable column key, result-set alias and match field name.
    field: &'static str,
    /// Trusted `table.column` expression of the repository query.
    sql: &'static str,
    /// Translation key of the field name.
    label_key: &'static str,
}

/// One searchable monitoring relation.
#[derive(Debug, Clone, Copy)]
struct SearchSource {
    /// Trusted `FROM` clause with its alias.
    table: &'static str,
    /// Trusted id expression of the record identity.
    id_sql: &'static str,
    /// Display label: the record label and a match field.
    label: SearchColumn,
    /// Further identity values approved for matching.
    secondary: &'static [SearchColumn],
}

/// Profiles, matched by name and slug: the profile list search owns exactly
/// those two identity fields, so global search reuses its semantics.
const PROFILE_SOURCE: SearchSource = SearchSource {
    table: "monitoring_profile p",
    id_sql: "p.id",
    label: SearchColumn {
        field: "name",
        sql: "p.name",
        label_key: "observability.profile.columns.name",
    },
    secondary: &[SearchColumn {
        field: "slug",
        sql: "p.slug",
        label_key: "observability.profile.columns.slug",
    }],
};

/// Query sources, matched by name only. `query_url` and its credential binding
/// are configuration secrets and stay out of identity search.
const QUERY_SOURCE_SOURCE: SearchSource = SearchSource {
    table: "monitoring_query_source s",
    id_sql: "s.id",
    label: SearchColumn {
        field: "name",
        sql: "s.name",
        label_key: "observability.source.columns.name",
    },
    secondary: &[],
};

/// Alert sources, matched by name only. `query_url` and its credential binding
/// stay out of identity search.
const ALERT_SOURCE_SOURCE: SearchSource = SearchSource {
    table: "monitoring_alert_source s",
    id_sql: "s.id",
    label: SearchColumn {
        field: "name",
        sql: "s.name",
        label_key: "observability.alertSource.columns.name",
    },
    secondary: &[],
};

/// Metric sets, matched by name.
const METRIC_SET_SOURCE: SearchSource = SearchSource {
    table: "monitoring_metric_set",
    id_sql: "id",
    label: SearchColumn {
        field: "name",
        sql: "name",
        label_key: "observability.set.columns.name",
    },
    secondary: &[],
};

/// Metric queries, matched by name and by the display label an operator reads in
/// the inspector. The raw `query` text is never a match or snippet source.
const METRIC_QUERY_SOURCE: SearchSource = SearchSource {
    table: "monitoring_metric_query",
    id_sql: "id",
    label: SearchColumn {
        field: "name",
        sql: "name",
        label_key: "observability.metric.columns.name",
    },
    secondary: &[SearchColumn {
        field: "label",
        sql: "label",
        label_key: "observability.metric.label",
    }],
};

/// Exporters, matched by name.
const EXPORTER_SOURCE: SearchSource = SearchSource {
    table: "monitoring_exporter",
    id_sql: "id",
    label: SearchColumn {
        field: "name",
        sql: "name",
        label_key: "observability.exporter.columns.name",
    },
    secondary: &[],
};

/// Profiles ranked by label for one search request.
pub async fn search_profiles(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &PROFILE_SOURCE, whole_query, terms, window).await
}

/// Query sources ranked by label for one search request.
pub async fn search_query_sources(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &QUERY_SOURCE_SOURCE, whole_query, terms, window).await
}

/// Alert sources ranked by label for one search request.
pub async fn search_alert_sources(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &ALERT_SOURCE_SOURCE, whole_query, terms, window).await
}

/// Metric sets ranked by label for one search request.
pub async fn search_metric_sets(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &METRIC_SET_SOURCE, whole_query, terms, window).await
}

/// Metric queries ranked by label for one search request.
pub async fn search_metric_queries(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &METRIC_QUERY_SOURCE, whole_query, terms, window).await
}

/// Exporters ranked by label for one search request.
pub async fn search_exporters(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &EXPORTER_SOURCE, whole_query, terms, window).await
}

/// Target rules, matched by their readable identity.
///
/// A rule has no name column, but every rule surface shows the generated
/// `Rule <id prefix>` label and the profiles the rule targets, so that composed
/// identity is what a caller can search. The `match` predicate document is never
/// selected, matched or quoted: its vocabulary is not a record identity, and
/// indexing it would turn a generic word into a hit.
const TARGET_RULE_SOURCE: SearchSource = SearchSource {
    table: "monitoring_target_rule r",
    id_sql: "r.id",
    label: SearchColumn {
        field: "label",
        sql: "('Rule ' || substr(r.id::text, 1, 8) || COALESCE(' · ' || (SELECT string_agg(p.name, ', ' ORDER BY trp.sort_order, trp.id) FROM monitoring_target_rule_profile trp JOIN monitoring_profile p ON p.id = trp.profile_id WHERE trp.rule_id = r.id), ''))",
        label_key: "observability.rule.label",
    },
    secondary: &[],
};

/// Target rules ranked by label for one search request.
pub async fn search_target_rules(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    search_source(pool, &TARGET_RULE_SOURCE, whole_query, terms, window).await
}

async fn search_source(
    pool: &PgPool,
    source: &'static SearchSource,
    whole_query: &str,
    terms: &[String],
    window: i64,
) -> Result<MonitoringSearchPage, AppError> {
    if terms.is_empty() {
        // A blank request never becomes a listing of the table.
        return Ok(MonitoringSearchPage {
            records: Vec::new(),
            total: 0,
        });
    }
    let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
    builder.push(source.id_sql).push(" AS id, ");
    push_search_column(&mut builder, source.label);
    for column in source.secondary {
        builder.push(", ");
        push_search_column(&mut builder, *column);
    }
    builder
        .push(", count(*) OVER () AS total FROM ")
        .push(source.table);

    // Every term must appear in at least one identity value: the same all-terms
    // rule the inventory dataset applies, so a second word narrows the result
    // instead of widening it. `strpos(lower(..), term)` keeps `%` and `_` of the
    // caller's text literal - a `LIKE` pattern would let them act as wildcards
    // and admit rows the match classifier then cannot attribute to a field.
    for (index, term) in terms.iter().enumerate() {
        builder.push(if index == 0 { " WHERE (" } else { " AND (" });
        for (column_index, column) in identity_columns(source).enumerate() {
            if column_index > 0 {
                builder.push(" OR ");
            }
            builder.push("strpos(lower(COALESCE((");
            builder.push(column.sql);
            builder.push(")::text, '')), ");
            builder.push_bind(term.to_lowercase());
            builder.push(") > 0");
        }
        builder.push(")");
    }

    push_label_rank_order_by(&mut builder, source.label.sql, source.id_sql, whole_query);
    builder.push(" LIMIT ").push_bind(window);

    let rows = builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    collect_search_page(source, &rows)
}

/// The label column followed by the secondary identity columns.
fn identity_columns(source: &SearchSource) -> impl Iterator<Item = SearchColumn> + '_ {
    std::iter::once(source.label).chain(source.secondary.iter().copied())
}

fn push_search_column(builder: &mut QueryBuilder<Postgres>, column: SearchColumn) {
    // One declaration drives the select list, the match predicate and the
    // snippet fields, so an identity column cannot differ between them.
    builder
        .push("COALESCE((")
        .push(column.sql)
        .push(")::text, '') AS ")
        .push(column.field);
}

fn collect_search_page(
    source: &SearchSource,
    rows: &[PgRow],
) -> Result<MonitoringSearchPage, AppError> {
    let total: i64 = match rows.first() {
        Some(row) => row.try_get("total").map_err(classify_sqlx_error_owned)?,
        None => 0,
    };
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = row.try_get("id").map_err(classify_sqlx_error_owned)?;
        let mut label = String::new();
        let mut fields = Vec::with_capacity(1 + source.secondary.len());
        for column in identity_columns(source) {
            let value: String = row
                .try_get(column.field)
                .map_err(classify_sqlx_error_owned)?;
            let value = value.trim().to_owned();
            if value.is_empty() {
                continue;
            }
            if column.field == source.label.field {
                label.clone_from(&value);
            }
            fields.push(MonitoringSearchField {
                field: column.field,
                label_key: column.label_key,
                value,
            });
        }
        // A row without its display label has no identity to report.
        if label.is_empty() {
            continue;
        }
        records.push(MonitoringSearchRecord { id, label, fields });
    }
    Ok(MonitoringSearchPage { records, total })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;
    use sqlx::postgres::PgPoolOptions;

    use super::*;

    fn unreachable_pool() -> PgPool {
        PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgres://invalid:invalid@127.0.0.1:1/invalid")
            .expect("lazy PostgreSQL pool")
    }

    fn query_source(source_type: &str, query_url: &str) -> MonitoringQuerySourceConfig {
        MonitoringQuerySourceConfig {
            source_type: source_type.to_string(),
            query_url: Some(query_url.to_string()),
            ..MonitoringQuerySourceConfig::default()
        }
    }

    #[test]
    fn labels_keep_scalars_and_drop_structured_values() {
        let labels = labels_from_value(Some(json!({
            "text": "node",
            "count": 2.5,
            "enabled": true,
            "nested": {"region": "eu"},
            "list": ["a"],
            "missing": null
        })));

        assert_eq!(
            labels,
            HashMap::from([
                ("count".to_string(), "2.5".to_string()),
                ("enabled".to_string(), "true".to_string()),
                ("text".to_string(), "node".to_string()),
            ])
        );
    }

    #[test]
    fn option_merge_is_shallow_and_ignores_non_object_sides() {
        let merged = merge_json_objects(
            json!({
                "display": {"warning": 70, "critical": 90},
                "step": 5,
                "shared": "source"
            }),
            json!({
                "display": {"warning": 80},
                "shared": "assignment"
            }),
        );
        assert_eq!(
            merged,
            json!({
                "display": {"warning": 80},
                "step": 5,
                "shared": "assignment"
            })
        );
        assert_eq!(
            merge_json_objects(Value::Null, json!({"assignment": true})),
            json!({"assignment": true})
        );
        assert_eq!(
            merge_json_objects(json!({"source": true}), Value::Bool(false)),
            json!({"source": true})
        );
    }

    #[test]
    fn database_timeout_rejects_negative_values_without_clamping() {
        assert_eq!(timeout_from_database(-1), None);
        assert_eq!(timeout_from_database(0), Some(0));
        assert_eq!(
            timeout_from_database(i32::MAX),
            Some(u64::try_from(i32::MAX).expect("i32::MAX fits u64"))
        );
    }

    #[test]
    fn global_sources_keep_last_candidate_and_preserve_precedence_order() {
        let sources = resolve_global_query_sources([
            query_source("prometheus", "https://prometheus.example/api/v1/query"),
            query_source("zabbix", "https://zabbix.example/old"),
            query_source("zabbix", "https://zabbix.example/new"),
            query_source(
                "victoriametrics",
                "https://victoriametrics.example/api/v1/query",
            ),
        ]);

        assert_eq!(
            sources
                .iter()
                .map(|source| source.source_type.as_str())
                .collect::<Vec<_>>(),
            vec!["victoriametrics", "zabbix", "prometheus"],
            "database weight/id precedence must survive cross-type deduplication"
        );
        assert_eq!(
            sources[1].query_url.as_deref(),
            Some("https://zabbix.example/new")
        );
    }

    #[test]
    fn grouped_batches_preserve_database_order_within_each_group() {
        let first_group = Uuid::from_u128(1);
        let second_group = Uuid::from_u128(2);
        let mut groups = HashMap::new();

        push_grouped(&mut groups, first_group, "first");
        push_grouped(&mut groups, second_group, "other");
        push_grouped(&mut groups, first_group, "second");

        assert_eq!(groups[&first_group], vec!["first", "second"]);
        assert_eq!(groups[&second_group], vec!["other"]);
    }

    #[test]
    fn metric_set_item_overrides_win_while_list_visibility_is_additive() {
        let presentation = resolve_metric_set_item_presentation(
            Some("Set label".to_string()),
            Some("Metric label".to_string()),
            None,
            Some("ms".to_string()),
            false,
            true,
        );

        assert_eq!(presentation.label.as_deref(), Some("Set label"));
        assert_eq!(presentation.unit.as_deref(), Some("ms"));
        assert!(presentation.show_in_list);
    }

    #[tokio::test]
    async fn empty_identifier_batches_skip_database_access() {
        let pool = unreachable_pool();

        assert!(
            fetch_host_overrides_for_hosts(&pool, &[])
                .await
                .expect("empty host batch")
                .is_empty()
        );
        assert!(
            fetch_metric_queries_for_exporters(&pool, &[])
                .await
                .expect("empty exporter batch")
                .is_empty()
        );
        assert!(
            fetch_metric_set_items(&pool, &[])
                .await
                .expect("empty metric-set batch")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn host_override_fetch_classifies_database_outage_as_unavailable() {
        let error = fetch_host_overrides_for_hosts(&unreachable_pool(), &[Uuid::from_u128(1)])
            .await
            .expect_err("unreachable PostgreSQL must fail the batch");

        assert!(matches!(error, AppError::DatabaseUnavailable(_)));
    }
}
