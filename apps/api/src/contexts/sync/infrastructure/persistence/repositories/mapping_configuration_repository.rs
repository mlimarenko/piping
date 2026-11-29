//! Persistence of immutable mapping configuration versions and their mappings.

use chrono::Utc;
use sqlx::{PgConnection, PgPool, QueryBuilder, Row};
use uuid::Uuid;

use super::super::local_inventory_target::begin_domain_transaction;
pub use crate::contexts::sync::domain::MappingConfigDocument;
use crate::contexts::sync::domain::inventory_selection::PullSelection;
use crate::contexts::sync::domain::{
    AbsencePolicy, ConflictMode, EntityMapping, FieldMapping, MappingConfiguration,
    MappingConfigurationStatus, MappingDirection, MappingRef, MappingTarget,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::search::domain::push_label_rank_order_by;
use piping_inventory_domain::shared::list_query::{
    ListColumn, SortSpec, WhereState, push_order_by, push_string_in,
};

pub const MAPPING_CONFIGURATION_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "LOWER(mc.name)", "sync.mapping.nameColumn"),
    ListColumn::sortable("versions", "mc.version_id", "sync.mapping.versionsLabel"),
    ListColumn::enum_filter(
        "direction",
        "mc.direction",
        "mc.direction",
        "sync.mapping.directionLabel",
    ),
    ListColumn::sortable(
        "provider_id",
        "mc.source_provider_id::text",
        "sync.mapping.providerLabel",
    ),
];

#[derive(Debug, Clone, Default)]
pub struct MappingConfigurationListFilters {
    pub search: Option<String>,
    pub direction: Vec<String>,
}

impl MappingConfigurationListFilters {
    #[must_use]
    pub fn has_advanced_filters(&self) -> bool {
        self.search
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            || !self.direction.is_empty()
    }
}

/// Mapping filters and, for a request, the source providers admitted by its policy.
#[derive(Debug, Clone, Copy, Default)]
pub struct MappingConfigurationScope<'a> {
    pub provider_id: Option<Uuid>,
    pub logical_id: Option<Uuid>,
    pub version_id: Option<i32>,
    pub readable_sources: Option<&'a [Uuid]>,
}

/// Approved search projection of one mapping configuration.
///
/// The logical id is the stable record identity across versions; the name is
/// the only matched and quoted value.
#[derive(Debug, Clone)]
pub struct MappingConfigurationSearchRecord {
    pub logical_id: Uuid,
    pub version_id: i32,
    pub name: String,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait MappingConfigurationRepository: Send + Sync {
    /// Insert a new (logical_id, version_id) row. UPDATE is never allowed.
    async fn insert_new_version(
        &self,
        configuration: &MappingConfiguration,
        entity_mappings: &[EntityMapping],
        field_mappings: &[FieldMapping],
    ) -> Result<(), AppError>;

    /// Fetch a single (logical_id, version_id) tuple.
    async fn get(
        &self,
        logical_id: Uuid,
        version_id: i32,
    ) -> Result<Option<MappingConfiguration>, AppError>;

    /// Fetch a single configuration version with its entity and field mappings.
    fn get_document(
        &self,
        logical_id: Uuid,
        version_id: i32,
    ) -> impl Future<Output = Result<Option<MappingConfigDocument>, AppError>> + Send;

    /// List all versions for a given `logical_id`, ordered ascending.
    async fn list_versions_for_logical_id(
        &self,
        logical_id: Uuid,
    ) -> Result<Vec<MappingConfiguration>, AppError>;

    /// Resolve the active configuration for a (source_provider_id, target)
    /// pair. The local-inventory target matches rows whose `target_provider_id`
    /// column is NULL. Returns None when no active version exists.
    async fn get_active_for_provider_pair(
        &self,
        source_provider_id: Uuid,
        target: MappingTarget,
    ) -> Result<Option<MappingConfiguration>, AppError>;

    /// Page over mapping configurations, optionally scoped to a provider and/or logical id.
    async fn list(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError>;
    async fn count(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError>;

    /// Page over all configurations for a provider (as source OR target).
    async fn list_for_provider(
        &self,
        provider_id: Uuid,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError>;
    async fn list_for_provider_logical_id(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError>;
    async fn count_for_provider(
        &self,
        provider_id: Uuid,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError>;
    async fn count_for_provider_logical_id(
        &self,
        provider_id: Uuid,
        logical_id: Uuid,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError>;

    /// Soft-retire a version. Sets status='retired' + `retired_at=now()`.
    /// Does NOT physically delete rows.
    async fn retire(&self, logical_id: Uuid, version_id: i32) -> Result<(), AppError>;

    /// The typed absence policy of one immutable version, or `None` when the
    /// version does not exist.
    ///
    /// The mapping version is the only owner of this value. An unrecognised
    /// stored value is an error rather than the safe default: a version that was
    /// configured to remove must not silently start retaining, and a retaining
    /// version must never be read as destructive.
    async fn absence_policy(
        &self,
        logical_id: Uuid,
        version_id: i32,
    ) -> Result<Option<AbsencePolicy>, AppError>;
}

#[derive(Clone)]
pub struct SqlxMappingConfigurationRepository {
    pool: PgPool,
}

impl SqlxMappingConfigurationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Identity projection of one mapping configuration for portal search.
    ///
    /// A configuration is one logical record with immutable versions, so the
    /// identity is `logical_id` and the label is the name of the newest version
    /// that matched. Only `name` is matched, selected and ranked: the entity and
    /// field mappings, provider identifiers and descriptions stay out of search.
    pub async fn search_identity(
        &self,
        whole_query: &str,
        terms: &[String],
        limit: i64,
    ) -> Result<(Vec<MappingConfigurationSearchRecord>, i64), AppError> {
        if terms.is_empty() {
            return Ok((Vec::new(), 0));
        }

        let mut count_builder = QueryBuilder::new(
            "SELECT COUNT(DISTINCT mc.logical_id)::bigint AS total FROM mapping_configurations mc",
        );
        push_identity_search(&mut count_builder, terms);
        let row = count_builder.build().fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;

        let mut builder = QueryBuilder::new(
            r#"
            SELECT latest.logical_id, latest.version_id, latest.name
            FROM (
                SELECT DISTINCT ON (mc.logical_id) mc.logical_id, mc.version_id, mc.name
                FROM mapping_configurations mc"#,
        );
        push_identity_search(&mut builder, terms);
        builder.push(" ORDER BY mc.logical_id, mc.version_id DESC");
        builder.push(") latest");
        push_label_rank_order_by(
            &mut builder,
            "latest.name",
            "latest.logical_id",
            whole_query,
        );
        builder.push(" LIMIT ");
        builder.push_bind(limit);

        let rows = builder.build().fetch_all(&self.pool).await?;
        let items = rows
            .iter()
            .map(|row| {
                Ok(MappingConfigurationSearchRecord {
                    logical_id: row.try_get("logical_id")?,
                    version_id: row.try_get("version_id")?,
                    name: row.try_get("name")?,
                })
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        Ok((items, total))
    }

    /// Lock and read the complete version in the caller's target transaction.
    pub async fn lock_document(
        transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        reference: crate::contexts::sync::domain::MappingRef,
    ) -> Result<Option<MappingConfigDocument>, AppError> {
        let row = sqlx::query(
            "SELECT logical_id, version_id, name, description, source_provider_id, target_provider_id, status, direction, conflict_mode, absence_policy, selection, created_by, created_at, retired_at FROM mapping_configurations WHERE logical_id = $1 AND version_id = $2 FOR UPDATE",
        ).bind(reference.logical_id).bind(reference.version_id).fetch_optional(&mut **transaction).await?;
        let Some(row) = row else { return Ok(None) };
        let configuration = parse_row(&row)?;
        let entity_rows = sqlx::query(
            "SELECT id, mapping_config_logical_id, mapping_config_version_id, source_entity, target_entity, enabled, created_at FROM entity_mappings WHERE mapping_config_logical_id = $1 AND mapping_config_version_id = $2 ORDER BY created_at ASC, id ASC FOR UPDATE",
        ).bind(reference.logical_id).bind(reference.version_id).fetch_all(&mut **transaction).await?;
        let field_rows = sqlx::query(
            "SELECT fm.id, fm.entity_mapping_id, fm.source_field, fm.target_field, fm.forward_transform, fm.reverse_transform, fm.round_trip_critical, fm.created_at FROM field_mappings fm INNER JOIN entity_mappings em ON em.id = fm.entity_mapping_id WHERE em.mapping_config_logical_id = $1 AND em.mapping_config_version_id = $2 ORDER BY em.created_at ASC, em.id ASC, fm.created_at ASC, fm.id ASC FOR UPDATE OF fm",
        ).bind(reference.logical_id).bind(reference.version_id).fetch_all(&mut **transaction).await?;
        let entity_mappings = entity_rows
            .iter()
            .map(parse_entity_row)
            .collect::<Result<Vec<_>, _>>()?;
        let field_mappings = field_rows
            .iter()
            .map(parse_field_row)
            .collect::<Result<Vec<_>, _>>()?;
        let source_domain_id =
            sqlx::query_scalar::<_, Uuid>("SELECT domain_id FROM sync_provider WHERE id=$1")
                .bind(configuration.source_provider_id)
                .fetch_optional(&mut **transaction)
                .await?
                .ok_or_else(|| AppError::Conflict("Mapping source domain is unavailable".into()))?;
        Ok(Some(MappingConfigDocument {
            reference: configuration.mapping_ref(),
            name: configuration.name,
            description: configuration.description,
            source_provider_id: configuration.source_provider_id,
            source_domain_id,
            target: configuration.target,
            status: configuration.status,
            direction: configuration.direction,
            conflict_mode: configuration.conflict_mode,
            absence_policy: configuration.absence_policy,
            selection: configuration.selection,
            created_by: configuration.created_by,
            created_at: configuration.created_at,
            retired_at: configuration.retired_at,
            entity_mappings,
            field_mappings,
        }))
    }

    /// Only persisted addresses are loaded to decide visibility, never selectors
    /// or names from a source the actor has not yet been allowed to read.
    pub(crate) async fn source_addresses(
        &self,
        scope: MappingConfigurationScope<'_>,
    ) -> Result<Vec<(Uuid, Uuid)>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::source_addresses_on(&mut connection, scope).await
    }

    pub(crate) async fn source_addresses_on(
        connection: &mut PgConnection,
        scope: MappingConfigurationScope<'_>,
    ) -> Result<Vec<(Uuid, Uuid)>, AppError> {
        let mut builder = QueryBuilder::new(
            "SELECT DISTINCT mc.source_provider_id, sp.domain_id \
             FROM mapping_configurations mc JOIN sync_provider sp ON sp.id = mc.source_provider_id \
             WHERE TRUE",
        );
        push_mapping_configuration_scope_predicates(&mut builder, scope);
        Ok(builder.build_query_as().fetch_all(connection).await?)
    }

    pub(crate) async fn latest_readable_version(
        &self,
        logical_id: Uuid,
        readable_sources: &[Uuid],
    ) -> Result<Option<i32>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT max(version_id) FROM mapping_configurations \
             WHERE logical_id = $1 AND source_provider_id = ANY($2)",
        )
        .bind(logical_id)
        .bind(readable_sources)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Expand an already admitted summary without re-reading the selector by
    /// logical id alone. Child rows must still belong to the same source version.
    pub(crate) async fn document_from_configuration(
        &self,
        configuration: MappingConfiguration,
    ) -> Result<MappingConfigDocument, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::document_from_configuration_on(&mut connection, configuration).await
    }

    /// Read the immutable version in the caller's snapshot, without row locks.
    pub(crate) async fn read_document_on(
        connection: &mut PgConnection,
        reference: MappingRef,
    ) -> Result<Option<MappingConfigDocument>, AppError> {
        let Some(configuration) =
            read_configuration_on(connection, reference.logical_id, reference.version_id).await?
        else {
            return Ok(None);
        };
        Self::document_from_configuration_on(connection, configuration)
            .await
            .map(Some)
    }

    async fn document_from_configuration_on(
        connection: &mut PgConnection,
        configuration: MappingConfiguration,
    ) -> Result<MappingConfigDocument, AppError> {
        let logical_id = configuration.logical_id;
        let version_id = configuration.version_id;
        let provider_id = configuration.source_provider_id;
        let entity_rows = sqlx::query(
            r#"
            SELECT em.id, em.mapping_config_logical_id, em.mapping_config_version_id,
                   em.source_entity, em.target_entity, em.enabled, em.created_at
            FROM entity_mappings em
            JOIN mapping_configurations mc
              ON mc.logical_id = em.mapping_config_logical_id
             AND mc.version_id = em.mapping_config_version_id
            WHERE mc.logical_id = $1 AND mc.version_id = $2 AND mc.source_provider_id = $3
            ORDER BY em.created_at ASC, em.id ASC
            "#,
        )
        .bind(logical_id)
        .bind(version_id)
        .bind(provider_id)
        .fetch_all(&mut *connection)
        .await?;
        let field_rows = sqlx::query(
            r#"
            SELECT fm.id, fm.entity_mapping_id, fm.source_field, fm.target_field,
                   fm.forward_transform, fm.reverse_transform, fm.round_trip_critical, fm.created_at
            FROM field_mappings fm
            JOIN entity_mappings em ON em.id = fm.entity_mapping_id
            JOIN mapping_configurations mc
              ON mc.logical_id = em.mapping_config_logical_id
             AND mc.version_id = em.mapping_config_version_id
            WHERE mc.logical_id = $1 AND mc.version_id = $2 AND mc.source_provider_id = $3
            ORDER BY em.created_at ASC, em.id ASC, fm.created_at ASC, fm.id ASC
            "#,
        )
        .bind(logical_id)
        .bind(version_id)
        .bind(provider_id)
        .fetch_all(&mut *connection)
        .await?;
        let source_domain_id =
            sqlx::query_scalar("SELECT domain_id FROM sync_provider WHERE id=$1")
                .bind(provider_id)
                .fetch_optional(connection)
                .await?
                .ok_or_else(|| AppError::Conflict("Mapping source domain is unavailable".into()))?;
        Ok(MappingConfigDocument {
            reference: configuration.mapping_ref(),
            name: configuration.name,
            description: configuration.description,
            source_provider_id: provider_id,
            source_domain_id,
            target: configuration.target,
            status: configuration.status,
            direction: configuration.direction,
            conflict_mode: configuration.conflict_mode,
            absence_policy: configuration.absence_policy,
            selection: configuration.selection,
            created_by: configuration.created_by,
            created_at: configuration.created_at,
            retired_at: configuration.retired_at,
            entity_mappings: entity_rows
                .iter()
                .map(parse_entity_row)
                .collect::<Result<_, _>>()?,
            field_mappings: field_rows
                .iter()
                .map(parse_field_row)
                .collect::<Result<_, _>>()?,
        })
    }

    async fn list_scoped(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError> {
        let mut builder = QueryBuilder::new(
            r#"
            SELECT logical_id, version_id, name, description,
                   source_provider_id, target_provider_id,
                   status, direction, conflict_mode, absence_policy, selection,
                   created_by, created_at, retired_at
            FROM mapping_configurations mc
            WHERE TRUE"#,
        );
        push_mapping_configuration_scope_predicates(&mut builder, scope);
        push_mapping_configuration_filter_predicates(&mut builder, filters);
        push_order_by(
            &mut builder,
            MAPPING_CONFIGURATION_COLUMNS,
            sort,
            "mc.logical_id, mc.version_id DESC",
        );
        if sort.is_some() {
            builder.push(", mc.version_id DESC, mc.logical_id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder.build().fetch_all(&self.pool).await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(parse_row(row)?);
        }
        Ok(out)
    }

    async fn count_scoped(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError> {
        let mut builder = QueryBuilder::new(
            r#"
            SELECT COUNT(*)::bigint AS total
            FROM mapping_configurations mc
            WHERE TRUE"#,
        );
        push_mapping_configuration_scope_predicates(&mut builder, scope);
        push_mapping_configuration_filter_predicates(&mut builder, filters);

        let row = builder.build().fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        u64::try_from(total).map_err(|_| {
            AppError::Internal(format!(
                "mapping configuration count overflowed u64: {total}"
            ))
        })
    }
}

async fn read_configuration_on(
    connection: &mut PgConnection,
    logical_id: Uuid,
    version_id: i32,
) -> Result<Option<MappingConfiguration>, AppError> {
    let row = sqlx::query(
        r#"
        SELECT logical_id, version_id, name, description,
               source_provider_id, target_provider_id,
               status, direction, conflict_mode, absence_policy, selection,
               created_by, created_at, retired_at
        FROM mapping_configurations
        WHERE logical_id = $1 AND version_id = $2
        "#,
    )
    .bind(logical_id)
    .bind(version_id)
    .fetch_optional(connection)
    .await?;
    row.as_ref().map(parse_row).transpose()
}

fn push_mapping_configuration_scope_predicates(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    scope: MappingConfigurationScope<'_>,
) {
    if let Some(provider_id) = scope.provider_id {
        builder.push(" AND (mc.source_provider_id = ");
        builder.push_bind(provider_id);
        builder.push(" OR mc.target_provider_id = ");
        builder.push_bind(provider_id);
        builder.push(")");
    }
    if let Some(logical_id) = scope.logical_id {
        builder.push(" AND mc.logical_id = ");
        builder.push_bind(logical_id);
    }
    if let Some(version_id) = scope.version_id {
        builder.push(" AND mc.version_id = ");
        builder.push_bind(version_id);
    }
    if let Some(source_ids) = scope.readable_sources {
        builder
            .push(" AND mc.source_provider_id = ANY(")
            .push_bind(source_ids.to_vec())
            .push(")");
    }
}

fn push_mapping_configuration_filter_predicates(
    builder: &mut QueryBuilder<sqlx::Postgres>,
    filters: &MappingConfigurationListFilters,
) {
    if !filters.direction.is_empty() {
        let mut where_state = WhereState::after_predicate();
        push_string_in(
            builder,
            &mut where_state,
            "mc.direction",
            &filters.direction,
        );
    }
    if let Some(search) = filters
        .search
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let pattern = format!("%{search}%");
        builder.push(" AND (");
        builder.push("mc.name ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" OR COALESCE(mc.description, '') ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" OR mc.logical_id::text ILIKE ");
        builder.push_bind(pattern);
        builder.push(")");
    }
}

/// Approved mapping-configuration identity predicate: the configuration name.
///
/// Deliberately narrower than the list filter: the description and the logical
/// id are not global search terms.
fn push_identity_search(builder: &mut QueryBuilder<sqlx::Postgres>, terms: &[String]) {
    builder.push(" WHERE (");
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        builder.push("mc.name ILIKE ");
        builder.push_bind(format!("%{term}%"));
    }
    builder.push(")");
}

fn parse_row(row: &sqlx::postgres::PgRow) -> Result<MappingConfiguration, AppError> {
    let status_text: String = row.try_get("status")?;
    let direction_text: String = row.try_get("direction")?;
    let conflict_mode_text: String = row.try_get("conflict_mode")?;
    Ok(MappingConfiguration {
        logical_id: row.try_get("logical_id")?,
        version_id: row.try_get("version_id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        source_provider_id: row.try_get("source_provider_id")?,
        target: MappingTarget::from_provider_column(row.try_get("target_provider_id")?),
        status: MappingConfigurationStatus::from_wire(&status_text).ok_or_else(|| {
            AppError::Internal(format!(
                "mapping_configurations row has invalid status: {status_text}"
            ))
        })?,
        direction: MappingDirection::from_wire(&direction_text).ok_or_else(|| {
            AppError::Internal(format!(
                "mapping_configurations row has invalid direction: {direction_text}"
            ))
        })?,
        conflict_mode: ConflictMode::from_wire(&conflict_mode_text).ok_or_else(|| {
            AppError::Internal(format!(
                "mapping_configurations row has invalid conflict_mode: {conflict_mode_text}"
            ))
        })?,
        absence_policy: AbsencePolicy::parse(&row.try_get::<String, _>("absence_policy")?)?,
        selection: parse_selection(row.try_get("selection")?)?,
        created_by: row.try_get("created_by")?,
        created_at: row.try_get("created_at")?,
        retired_at: row.try_get("retired_at")?,
    })
}

/// The stored selection of one version.
///
/// An unrecognised value is an error, never the full rule: a version saved as
/// selective must not silently start importing every source record.
fn parse_selection(raw: Option<serde_json::Value>) -> Result<Option<PullSelection>, AppError> {
    raw.map(|value| {
        serde_json::from_value(value).map_err(|error| {
            AppError::Internal(format!(
                "mapping_configurations row has invalid selection: {error}"
            ))
        })
    })
    .transpose()
}

fn parse_entity_row(row: &sqlx::postgres::PgRow) -> Result<EntityMapping, AppError> {
    Ok(EntityMapping {
        id: row.try_get("id")?,
        mapping_config_logical_id: row.try_get("mapping_config_logical_id")?,
        mapping_config_version_id: row.try_get("mapping_config_version_id")?,
        source_entity: row.try_get("source_entity")?,
        target_entity: row.try_get("target_entity")?,
        enabled: row.try_get("enabled")?,
        created_at: row.try_get("created_at")?,
    })
}

fn parse_field_row(row: &sqlx::postgres::PgRow) -> Result<FieldMapping, AppError> {
    Ok(FieldMapping {
        id: row.try_get("id")?,
        entity_mapping_id: row.try_get("entity_mapping_id")?,
        source_field: row.try_get("source_field")?,
        target_field: row.try_get("target_field")?,
        forward_transform_json: row.try_get("forward_transform")?,
        reverse_transform_json: row.try_get("reverse_transform")?,
        round_trip_critical: row.try_get("round_trip_critical")?,
        created_at: row.try_get("created_at")?,
    })
}

/// Retire every previous active version of the same logical id when this write
/// or an older version states a selection.
///
/// A selective rule must not leave a stale full rule of the same logical id
/// active: the target writer resolves the newest active version, but a stale
/// row can still authorise a pull that ignores the selection.
async fn retire_superseded_versions(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    configuration: &MappingConfiguration,
) -> Result<(), AppError> {
    let (previous_selection, latest, same_source): (bool, Option<i32>, bool) = sqlx::query_as(
        r#"
        SELECT coalesce(bool_or(selection IS NOT NULL), false),
               max(version_id),
               coalesce(bool_and(source_provider_id = $2), true)
        FROM mapping_configurations
        WHERE logical_id = $1
        "#,
    )
    .bind(configuration.logical_id)
    .bind(configuration.source_provider_id)
    .fetch_one(&mut **transaction)
    .await?;
    if !previous_selection && configuration.selection.is_none() {
        return Ok(());
    }
    if !same_source || latest.is_some_and(|version| version >= configuration.version_id) {
        return Err(AppError::Conflict(
            "sync.mapping_selection_revision_conflict".into(),
        ));
    }

    sqlx::query(
        r#"
        UPDATE mapping_configurations
        SET status = 'retired', retired_at = $3
        WHERE logical_id = $1 AND version_id < $2 AND status = 'active'
        "#,
    )
    .bind(configuration.logical_id)
    .bind(configuration.version_id)
    .bind(Utc::now())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Refuse a local-target rule that would compete with a selective rule in the
/// same source domain.
///
/// A selection changes what one local pull imports, while local inventory has a
/// single scope per domain. Until the authority policy arbitrates overlapping
/// rules, any pair where at least one side is selective is refused instead of
/// letting two rules write the same scope. Full rules keep their existing
/// behaviour: they never conflict with each other here.
async fn refuse_competing_local_rule(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    source_domain_id: Uuid,
    configuration: &MappingConfiguration,
) -> Result<(), AppError> {
    if !matches!(&configuration.target, MappingTarget::LocalInventory) {
        return Ok(());
    }

    let conflict: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1 FROM mapping_configurations mc
            INNER JOIN sync_provider sp ON sp.id = mc.source_provider_id
            WHERE mc.target_provider_id IS NULL
              AND mc.status = 'active'
              AND mc.logical_id <> $1
              AND sp.domain_id = $2
              AND ($3 OR mc.selection IS NOT NULL)
        )
        "#,
    )
    .bind(configuration.logical_id)
    .bind(source_domain_id)
    .bind(configuration.selection.is_some())
    .fetch_one(&mut **transaction)
    .await?;

    if conflict {
        return Err(AppError::Conflict("sync.mapping_selection_conflict".into()));
    }
    Ok(())
}

impl MappingConfigurationRepository for SqlxMappingConfigurationRepository {
    async fn insert_new_version(
        &self,
        configuration: &MappingConfiguration,
        entity_mappings: &[EntityMapping],
        field_mappings: &[FieldMapping],
    ) -> Result<(), AppError> {
        let selection = configuration
            .selection
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .map_err(|error| {
                AppError::Internal(format!("mapping configuration selection: {error}"))
            })?;

        // One mapping write per source domain, under the same advisory lock the
        // target writer takes: the retirement below and a concurrent pull commit
        // of a superseded version therefore cannot interleave. Lock order stays
        // domain advisory lock first, mapping rows second.
        let source_domain_id =
            sqlx::query_scalar::<_, Uuid>("SELECT domain_id FROM sync_provider WHERE id = $1")
                .bind(configuration.source_provider_id)
                .fetch_optional(&self.pool)
                .await?
                .ok_or_else(|| AppError::Conflict("Mapping source domain is unavailable".into()))?;
        let mut tx = begin_domain_transaction(&self.pool, source_domain_id).await?;

        if configuration.status == MappingConfigurationStatus::Active {
            refuse_competing_local_rule(&mut tx, source_domain_id, configuration).await?;
            retire_superseded_versions(&mut tx, configuration).await?;
        }

        sqlx::query(
            r#"
            INSERT INTO mapping_configurations (
                logical_id, version_id, name, description,
                source_provider_id, target_provider_id,
                status, direction, conflict_mode, absence_policy, selection,
                created_by, created_at, retired_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
            "#,
        )
        .bind(configuration.logical_id)
        .bind(configuration.version_id)
        .bind(&configuration.name)
        .bind(&configuration.description)
        .bind(configuration.source_provider_id)
        .bind(configuration.target.to_provider_column())
        .bind(configuration.status.as_str())
        .bind(configuration.direction.as_str())
        .bind(configuration.conflict_mode.as_str())
        .bind(configuration.absence_policy.as_str())
        .bind(selection)
        .bind(configuration.created_by)
        .bind(configuration.created_at)
        .bind(configuration.retired_at)
        .execute(&mut *tx)
        .await?;

        for entity in entity_mappings {
            sqlx::query(
                r#"
                INSERT INTO entity_mappings (
                    id, mapping_config_logical_id, mapping_config_version_id,
                    source_entity, target_entity, enabled, created_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7)
                "#,
            )
            .bind(entity.id)
            .bind(entity.mapping_config_logical_id)
            .bind(entity.mapping_config_version_id)
            .bind(&entity.source_entity)
            .bind(&entity.target_entity)
            .bind(entity.enabled)
            .bind(entity.created_at)
            .execute(&mut *tx)
            .await?;
        }

        for field in field_mappings {
            sqlx::query(
                r#"
                INSERT INTO field_mappings (
                    id, entity_mapping_id, source_field, target_field,
                    forward_transform, reverse_transform,
                    round_trip_critical, created_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                "#,
            )
            .bind(field.id)
            .bind(field.entity_mapping_id)
            .bind(&field.source_field)
            .bind(&field.target_field)
            .bind(&field.forward_transform_json)
            .bind(field.reverse_transform_json.as_ref())
            .bind(field.round_trip_critical)
            .bind(field.created_at)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(())
    }

    async fn get(
        &self,
        logical_id: Uuid,
        version_id: i32,
    ) -> Result<Option<MappingConfiguration>, AppError> {
        let mut connection = self.pool.acquire().await?;
        read_configuration_on(&mut connection, logical_id, version_id).await
    }

    async fn get_document(
        &self,
        logical_id: Uuid,
        version_id: i32,
    ) -> Result<Option<MappingConfigDocument>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::read_document_on(&mut connection, MappingRef::new(logical_id, version_id)).await
    }

    async fn list_versions_for_logical_id(
        &self,
        logical_id: Uuid,
    ) -> Result<Vec<MappingConfiguration>, AppError> {
        let rows = sqlx::query(
            r#"
            SELECT logical_id, version_id, name, description,
                   source_provider_id, target_provider_id,
                   status, direction, conflict_mode, absence_policy, selection,
                   created_by, created_at, retired_at
            FROM mapping_configurations
            WHERE logical_id = $1
            ORDER BY version_id ASC
            "#,
        )
        .bind(logical_id)
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(parse_row(row)?);
        }
        Ok(out)
    }

    async fn get_active_for_provider_pair(
        &self,
        source_provider_id: Uuid,
        target: MappingTarget,
    ) -> Result<Option<MappingConfiguration>, AppError> {
        let row = match target.to_provider_column() {
            Some(target_provider_id) => {
                sqlx::query(
                    r#"
                    SELECT logical_id, version_id, name, description,
                           source_provider_id, target_provider_id,
                           status, direction, conflict_mode, absence_policy, selection,
                           created_by, created_at, retired_at
                    FROM mapping_configurations
                    WHERE source_provider_id = $1
                      AND target_provider_id = $2
                      AND status = 'active'
                    ORDER BY version_id DESC
                    LIMIT 1
                    "#,
                )
                .bind(source_provider_id)
                .bind(target_provider_id)
                .fetch_optional(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    r#"
                    SELECT logical_id, version_id, name, description,
                           source_provider_id, target_provider_id,
                           status, direction, conflict_mode, absence_policy, selection,
                           created_by, created_at, retired_at
                    FROM mapping_configurations
                    WHERE source_provider_id = $1
                      AND target_provider_id IS NULL
                      AND status = 'active'
                    ORDER BY version_id DESC
                    LIMIT 1
                    "#,
                )
                .bind(source_provider_id)
                .fetch_optional(&self.pool)
                .await?
            }
        };

        match row {
            Some(row) => Ok(Some(parse_row(&row)?)),
            None => Ok(None),
        }
    }

    async fn list(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError> {
        self.list_scoped(scope, filters, sort, limit, offset).await
    }

    async fn count(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError> {
        self.count_scoped(scope, filters).await
    }

    async fn list_for_provider(
        &self,
        provider_id: Uuid,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError> {
        self.list_scoped(
            MappingConfigurationScope {
                provider_id: Some(provider_id),
                ..Default::default()
            },
            filters,
            sort,
            limit,
            offset,
        )
        .await
    }

    async fn count_for_provider(
        &self,
        provider_id: Uuid,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError> {
        self.count_scoped(
            MappingConfigurationScope {
                provider_id: Some(provider_id),
                ..Default::default()
            },
            filters,
        )
        .await
    }

    async fn list_for_provider_logical_id(
        &self,
        scope: MappingConfigurationScope<'_>,
        filters: &MappingConfigurationListFilters,
        sort: Option<&SortSpec>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MappingConfiguration>, AppError> {
        self.list_scoped(scope, filters, sort, limit, offset).await
    }

    async fn count_for_provider_logical_id(
        &self,
        provider_id: Uuid,
        logical_id: Uuid,
        filters: &MappingConfigurationListFilters,
    ) -> Result<u64, AppError> {
        self.count_scoped(
            MappingConfigurationScope {
                provider_id: Some(provider_id),
                logical_id: Some(logical_id),
                ..Default::default()
            },
            filters,
        )
        .await
    }

    async fn absence_policy(
        &self,
        logical_id: Uuid,
        version_id: i32,
    ) -> Result<Option<AbsencePolicy>, AppError> {
        let stored: Option<String> = sqlx::query_scalar(
            r#"
            SELECT absence_policy
            FROM mapping_configurations
            WHERE logical_id = $1 AND version_id = $2
            "#,
        )
        .bind(logical_id)
        .bind(version_id)
        .fetch_optional(&self.pool)
        .await?;

        match stored {
            None => Ok(None),
            Some(raw) => AbsencePolicy::parse(&raw).map(Some),
        }
    }

    async fn retire(&self, logical_id: Uuid, version_id: i32) -> Result<(), AppError> {
        let result = sqlx::query(
            r#"
            UPDATE mapping_configurations
            SET status = 'retired', retired_at = $3
            WHERE logical_id = $1 AND version_id = $2 AND status <> 'retired'
            "#,
        )
        .bind(logical_id)
        .bind(version_id)
        .bind(Utc::now())
        .execute(&self.pool)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AppError::NotFound(
                "mapping configuration not found or already retired".to_string(),
            ));
        }
        Ok(())
    }
}
