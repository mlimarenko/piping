use std::sync::Arc;

use serde_json::{Map, Value};
use sqlx::{Error as SqlxError, PgConnection, PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::repository::{ProviderGenerationState, ProviderListFilter, ProviderRepository};
use crate::contexts::sync::domain::{
    Provider, ProviderType, SYNC_PROVIDER_CONSUMER_TYPE, SYNC_PROVIDER_FIELD_KEY_API_TOKEN,
    SYNC_PROVIDER_FIELD_KEY_WEBHOOK_SECRET,
};
use piping_inventory_domain::access_control::domain::principal::ServicePrincipalStatus;
use piping_inventory_domain::access_control::domain::service_principal_preset::inventory_source_default_policy;
use piping_inventory_domain::access_control::infrastructure::SqlxPolicyRepository;
use piping_inventory_domain::errors::{
    AppError, classify_sqlx_error_owned, classify_sqlx_nowait_error,
};
use piping_inventory_domain::search::domain::push_label_rank_order_by;
use piping_inventory_domain::secrets::application::consumer_type::SYNC_PROVIDER_OWNER_SCOPE_TYPE;
use piping_inventory_domain::secrets::application::{
    ApplySecretFieldIntentInput, SecretFieldIntent, SecretFieldIntentService,
};
use piping_inventory_domain::secrets::infrastructure::persistence::SqlxSecretRepository;
use piping_inventory_domain::shared::list_query::{
    ListColumn, SortSpec, WhereState, list_sort_column, push_string_in,
};

pub const PROVIDER_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "name", "sources.columns.name"),
    ListColumn::enum_filter(
        "provider_type",
        "provider_type",
        "provider_type",
        "sources.columns.providerType",
    ),
    ListColumn::enum_filter(
        "is_enabled",
        "is_enabled",
        "is_enabled",
        "sources.columns.enabled",
    ),
];

#[derive(Clone)]
pub struct SqlxProviderRepository {
    pool: PgPool,
    secret_repository: SqlxSecretRepository,
}

#[derive(Debug)]
enum ProviderSecretCommand {
    Clear {
        field_key: &'static str,
    },
    Set {
        field_key: &'static str,
        value: String,
    },
}

/// Approved search projection of a sync provider.
///
/// The provider `config` (connection URL, token) is absent by construction, so
/// portal search cannot match it, rank it or quote it in a snippet.
#[derive(Debug, Clone)]
pub struct ProviderSearchRecord {
    pub id: Uuid,
    pub name: String,
    pub provider_type: String,
}

impl SqlxProviderRepository {
    pub(crate) async fn read_provider_on(
        connection: &mut PgConnection,
        provider_id: Uuid,
    ) -> Result<Option<Provider>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, domain_id, name, provider_type, config, is_enabled
            FROM sync_provider
            WHERE id = $1
            "#,
        )
        .bind(provider_id)
        .fetch_optional(connection)
        .await?;
        row.as_ref().map(map_provider_row).transpose()
    }

    pub fn new(pool: PgPool) -> Self {
        Self {
            pool: pool.clone(),
            secret_repository: SqlxSecretRepository::new(pool.clone()),
        }
    }

    async fn apply_secret_commands(
        &self,
        provider_id: Uuid,
        commands: Vec<ProviderSecretCommand>,
    ) -> Result<(), AppError> {
        if commands.is_empty() {
            return Ok(());
        }

        let intent_service =
            SecretFieldIntentService::new(Arc::new(self.secret_repository.clone()));

        for command in commands {
            let (field_key, intent, value) = match command {
                ProviderSecretCommand::Clear { field_key } => {
                    (field_key.to_string(), SecretFieldIntent::Clear, None)
                }
                ProviderSecretCommand::Set { field_key, value } => {
                    (field_key.to_string(), SecretFieldIntent::Set, Some(value))
                }
            };

            let input = ApplySecretFieldIntentInput {
                consumer_type: SYNC_PROVIDER_CONSUMER_TYPE.to_string(),
                consumer_id: provider_id,
                owner_scope_type: SYNC_PROVIDER_OWNER_SCOPE_TYPE.to_string(),
                owner_scope_id: provider_id,
                field_key,
                intent,
                value,
                secret_id: None,
            };
            let _ = intent_service.apply_intent(input).await?;
        }

        Ok(())
    }

    fn filter_sql(param: &str) -> Option<&'static str> {
        PROVIDER_COLUMNS
            .iter()
            .find_map(|column| column.filter.filter(|filter| filter.param == param))
            .map(|filter| filter.sql)
    }

    fn push_filters(builder: &mut QueryBuilder<Postgres>, filter: &ProviderListFilter) {
        let search =
            piping_inventory_domain::shared::list_query::search_pattern(filter.search.as_deref());
        let has_filter =
            !filter.provider_type.is_empty() || !filter.is_enabled.is_empty() || search.is_some();
        if !has_filter {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();

        if let Some(sql) = Self::filter_sql("provider_type") {
            push_string_in(builder, &mut where_state, sql, &filter.provider_type);
        }
        if let Some(pattern) = search.as_deref() {
            // Same approved identity columns as the portal search source: the
            // provider name and its type. The configuration document (URL, token)
            // is never matched.
            piping_inventory_domain::shared::list_query::push_search_ilike(
                builder,
                &mut where_state,
                &["name", "provider_type"],
                Some(pattern),
            );
        }
        if !filter.is_enabled.is_empty() {
            where_state.and(builder);
            builder.push("is_enabled IN (");
            let mut separated = builder.separated(", ");
            for value in &filter.is_enabled {
                separated.push_bind(*value);
            }
            builder.push(")");
        }
    }

    /// Identity projection of one sync provider for portal search.
    ///
    /// The provider `config` document holds the connection URL and the API or
    /// webhook token, so it is never selected: the predicate, the label and the
    /// match snippets read `name` and the provider type only.
    pub async fn search_identity(
        &self,
        whole_query: &str,
        terms: &[String],
        limit: i64,
    ) -> Result<(Vec<ProviderSearchRecord>, i64), AppError> {
        if terms.is_empty() {
            return Ok((Vec::new(), 0));
        }

        let mut count_builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*)::bigint AS total FROM sync_provider");
        push_identity_search(&mut count_builder, terms);
        let row = count_builder.build().fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;

        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT id, name, provider_type FROM sync_provider");
        push_identity_search(&mut builder, terms);
        push_label_rank_order_by(&mut builder, "name", "id", whole_query);
        builder.push(" LIMIT ");
        builder.push_bind(limit);

        let rows = builder.build().fetch_all(&self.pool).await?;
        let items = rows
            .iter()
            .map(|row| {
                Ok(ProviderSearchRecord {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    provider_type: row.try_get("provider_type")?,
                })
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        Ok((items, total))
    }
}

/// Approved sync-provider identity predicate: `name` and `provider_type` only.
///
/// Never `config`: that document carries the connection URL and credentials.
fn push_identity_search(builder: &mut QueryBuilder<Postgres>, terms: &[String]) {
    builder.push(" WHERE (");
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        let pattern = format!("%{term}%");
        builder.push("(name ILIKE ");
        builder.push_bind(pattern.clone());
        builder.push(" OR provider_type ILIKE ");
        builder.push_bind(pattern);
        builder.push(")");
    }
    builder.push(")");
}

impl ProviderRepository for SqlxProviderRepository {
    async fn update_domain_principal_status(
        &self,
        provider_id: Uuid,
        domain_id: Uuid,
        principal_id: Uuid,
        status: ServicePrincipalStatus,
    ) -> Result<bool, AppError> {
        let mut tx = self.pool.begin().await?;
        let attached: Option<Uuid> = sqlx::query_scalar(
            "SELECT service_principal_id FROM sync_provider \
             WHERE id = $1 AND domain_id = $2 AND service_principal_id = $3 FOR UPDATE",
        )
        .bind(provider_id)
        .bind(domain_id)
        .bind(principal_id)
        .fetch_optional(&mut *tx)
        .await?;
        if attached.is_none() {
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE service_principal SET status = $1, \
             revoked_at = CASE WHEN $1 = 'revoked' THEN COALESCE(revoked_at, now()) ELSE revoked_at END, \
             updated_at = now() \
             WHERE id = $2 AND kind = 'inventory_source' AND owner_domain_id = $3 \
             AND ((status <> 'revoked' AND revoked_at IS NULL) OR $1 = 'revoked')",
        )
        .bind(status.as_str())
        .bind(principal_id)
        .bind(domain_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(updated == 1)
    }

    async fn domain_principal(
        &self,
        provider_id: Uuid,
        domain_id: Uuid,
        enabled: Option<bool>,
    ) -> Result<Option<Uuid>, AppError> {
        Ok(sqlx::query_scalar(
            "SELECT service_principal_id FROM sync_provider \
             WHERE id = $1 AND domain_id = $2 AND ($3::boolean IS NULL OR is_enabled = $3)",
        )
        .bind(provider_id)
        .bind(domain_id)
        .bind(enabled)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn get_by_id(&self, provider_id: Uuid) -> Result<Option<Provider>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::read_provider_on(&mut connection, provider_id).await
    }

    async fn list(&self) -> Result<Vec<Provider>, AppError> {
        self.list_paginated(i64::MAX as usize, 0, None, ProviderListFilter::default())
            .await
    }

    async fn list_paginated(
        &self,
        limit: usize,
        offset: usize,
        sort: Option<SortSpec>,
        filter: ProviderListFilter,
    ) -> Result<Vec<Provider>, AppError> {
        let mut builder = QueryBuilder::new(
            "SELECT id, domain_id, name, provider_type, config, is_enabled FROM sync_provider",
        );
        Self::push_filters(&mut builder, &filter);
        let (sort_column, descending) = sort
            .as_ref()
            .and_then(|spec| {
                list_sort_column(PROVIDER_COLUMNS, &spec.key)
                    .map(|column| (column, spec.descending))
            })
            .unwrap_or(("name", false));
        builder.push(" ORDER BY ");
        builder.push(sort_column);
        builder.push(if descending { " DESC" } else { " ASC" });
        builder.push(", id ASC LIMIT ");
        builder.push_bind(limit as i64);
        builder.push(" OFFSET ");
        builder.push_bind(offset as i64);
        let rows = builder.build().fetch_all(&self.pool).await?;

        let mut providers = Vec::with_capacity(rows.len());
        for row in rows {
            let provider = map_provider_row(&row)?;
            providers.push(provider);
        }
        Ok(providers)
    }

    async fn count(&self, filter: ProviderListFilter) -> Result<usize, AppError> {
        let mut builder = QueryBuilder::new("SELECT COUNT(*) AS total FROM sync_provider");
        Self::push_filters(&mut builder, &filter);
        let row = builder.build().fetch_one(&self.pool).await?;
        let total: i64 = row.try_get("total")?;
        usize::try_from(total)
            .map_err(|_| AppError::Database("Provider count overflowed usize".to_string()))
    }

    async fn create(&self, provider: Provider) -> Result<Provider, AppError> {
        let (sanitized_config, secret_commands) =
            sanitize_and_extract_secret_commands(provider.config)?;

        let mut transaction = self.pool.begin().await?;
        let service_principal_id = if provider.domain_id == provider.id {
            // A new transport starts its own durable domain. The domain keeps
            // the same UUID as the provider for a conserved backfill shape.
            sqlx::query("INSERT INTO sync_domain (id, name) VALUES ($1, $2)")
                .bind(provider.domain_id)
                .bind(&provider.name)
                .execute(&mut *transaction)
                .await
                .map_err(map_provider_write_error)?;
            let principal_id: Uuid = sqlx::query_scalar(
                r#"
                INSERT INTO service_principal (name, slug, description, kind, owner_domain_id)
                VALUES (
                    left(COALESCE(NULLIF(btrim($2), ''), 'sync domain'), 150)
                        || ' [' || replace($1::uuid::text, '-', '') || ']',
                    'sync-' || replace($1::uuid::text, '-', ''),
                    'Inventory source principal for sync domain ' || $1::uuid::text,
                    'inventory_source', $1
                )
                RETURNING id
                "#,
            )
            .bind(provider.domain_id)
            .bind(&provider.name)
            .fetch_one(&mut *transaction)
            .await?;
            let policy = inventory_source_default_policy(principal_id, provider.domain_id);
            SqlxPolicyRepository::create_policy_on_executor(&mut *transaction, policy).await?;
            principal_id
        } else {
            // Attaching an existing domain never derives evidence from the
            // endpoint; the caller selected the exact domain explicitly.
            let exists = sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM sync_domain WHERE id = $1 FOR UPDATE",
            )
            .bind(provider.domain_id)
            .fetch_optional(&mut *transaction)
            .await?;
            if exists.is_none() {
                return Err(AppError::Validation("Domain not found".to_string()));
            }
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM service_principal \
                 WHERE kind = 'inventory_source' AND owner_domain_id = $1 FOR UPDATE",
            )
            .bind(provider.domain_id)
            .fetch_optional(&mut *transaction)
            .await?
            .ok_or_else(|| AppError::Conflict("Domain has no inventory source principal".into()))?
        };

        let row = sqlx::query(
            r#"
            INSERT INTO sync_provider (id, domain_id, name, provider_type, config, is_enabled, service_principal_id)
            VALUES ($1, $2, $3, $4, $5, $6, $7)
            RETURNING id, domain_id, name, provider_type, config, is_enabled
            "#,
        )
        .bind(provider.id)
        .bind(provider.domain_id)
        .bind(provider.name)
        .bind(provider_type_to_string(&provider.provider_type))
        .bind(sanitized_config)
        .bind(provider.is_enabled)
        .bind(service_principal_id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(map_provider_write_error)?;

        let created = map_provider_row(&row)?;
        transaction.commit().await?;
        self.apply_secret_commands(created.id, secret_commands)
            .await?;
        Ok(created)
    }

    async fn update(&self, provider: Provider) -> Result<Provider, AppError> {
        let (sanitized_config, secret_commands) =
            sanitize_and_extract_secret_commands(provider.config)?;

        let mut transaction = self.pool.begin().await?;
        let current = sqlx::query(
            "SELECT domain_id, provider_type, config FROM sync_provider WHERE id=$1 FOR UPDATE",
        )
        .bind(provider.id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or_else(|| AppError::NotFound("Provider not found".into()))?;
        if current.try_get::<Uuid, _>("domain_id")? != provider.domain_id {
            return Err(AppError::Conflict(
                "Domain identity cannot be reassigned".into(),
            ));
        }
        let has_bindings: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sync_inventory_binding WHERE domain_id=$1)",
        )
        .bind(provider.domain_id)
        .fetch_one(&mut *transaction)
        .await?;
        if has_bindings {
            if current.try_get::<String, _>("provider_type")?
                != provider_type_to_string(&provider.provider_type)
            {
                return Err(AppError::Conflict(
                    "A bound domain cannot change source type".into(),
                ));
            }
            let previous: Value = current.try_get("config")?;
            // The canonical write path has no continuity confirmation channel,
            // so an endpoint change on a bound domain fails closed instead of
            // silently reinterpreting every persisted binding.
            if crate::contexts::sync::domain::provider::endpoint_changed(
                &previous,
                &sanitized_config,
            ) {
                return Err(AppError::Conflict(
                    "Endpoint change for a bound domain requires a new domain identity".into(),
                ));
            }
        }

        let row = sqlx::query(
            r#"
            UPDATE sync_provider
            SET name = $2,
                provider_type = $3,
                config = $4,
                is_enabled = $5
            WHERE id = $1
            RETURNING id, domain_id, name, provider_type, config, is_enabled
            "#,
        )
        .bind(provider.id)
        .bind(provider.name)
        .bind(provider_type_to_string(&provider.provider_type))
        .bind(sanitized_config)
        .bind(provider.is_enabled)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(map_provider_write_error)?;

        let updated = row
            .map(|row| map_provider_row(&row))
            .transpose()?
            .ok_or_else(|| AppError::NotFound("Provider not found".to_string()))?;
        transaction.commit().await?;
        self.apply_secret_commands(updated.id, secret_commands)
            .await?;
        Ok(updated)
    }

    async fn delete(&self, provider_id: Uuid) -> Result<(), AppError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
            .execute(&mut *transaction)
            .await?;
        // A sender holding the transport can still need another connection to
        // persist its marker. Deletion must not occupy one waiting for it.
        if sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM sync_provider WHERE id = $1 FOR UPDATE NOWAIT",
        )
        .bind(provider_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(classify_sqlx_nowait_error)?
        .is_none()
        {
            return Err(AppError::NotFound("Provider not found".into()));
        }
        // Read a fresh snapshot after obtaining the lock. The sender holds this row
        // FOR SHARE while reserving the marker on a separate connection.
        let uncertain: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM sync_outbound_event
                WHERE source_id = $1 AND resource_type = 'dcim.sites'
                  AND lower(operation) = 'update'
                  AND payload->'site_update_attempt'->>'outcome' = 'possible'
            )",
        )
        .bind(provider_id)
        .fetch_one(&mut *transaction)
        .await?;
        if uncertain {
            return Err(AppError::Conflict(
                "live_update:transport_has_uncertain_attempt".into(),
            ));
        }
        piping_inventory_domain::secrets::infrastructure::persistence::repositories::secret_field_lifecycle::detach_consumer(
            &mut transaction, SYNC_PROVIDER_CONSUMER_TYPE, provider_id, SYNC_PROVIDER_OWNER_SCOPE_TYPE, provider_id,
        ).await?;
        // Only the transport is removed. Its durable domain, bindings and live
        // history stay for a later explicitly attached transport.
        let result = sqlx::query(
            r#"
            DELETE FROM sync_provider
            WHERE id = $1
            "#,
        )
        .bind(provider_id)
        .execute(&mut *transaction)
        .await?;

        if result.rows_affected() == 0 {
            return Err(AppError::NotFound("Provider not found".to_string()));
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn set_enabled(&self, provider_id: Uuid, is_enabled: bool) -> Result<Provider, AppError> {
        let row = sqlx::query(
            r#"
            UPDATE sync_provider
            SET is_enabled = $2
            WHERE id = $1
            RETURNING id, domain_id, name, provider_type, config, is_enabled
            "#,
        )
        .bind(provider_id)
        .bind(is_enabled)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_provider_write_error)?;

        row.map(|row| map_provider_row(&row))
            .transpose()?
            .ok_or_else(|| AppError::NotFound("Provider not found".to_string()))
    }

    async fn lock_generation_state(
        &self,
        transaction: &mut sqlx::Transaction<'_, Postgres>,
        provider_id: Uuid,
    ) -> Result<Option<ProviderGenerationState>, AppError> {
        let row =
            sqlx::query("SELECT is_enabled, config FROM sync_provider WHERE id = $1 FOR SHARE")
                .bind(provider_id)
                .fetch_optional(&mut **transaction)
                .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let is_enabled: bool = row.try_get("is_enabled")?;
        let config: Value = row.try_get("config")?;
        Ok(Some(ProviderGenerationState { is_enabled, config }))
    }
}

fn map_provider_write_error(error: SqlxError) -> AppError {
    if let SqlxError::Database(db_error) = &error {
        let is_unique = db_error.code().map(|code| code == "23505").unwrap_or(false);
        let constraint = db_error.constraint().unwrap_or_default();
        if is_unique && constraint.contains("sync_provider_name") {
            return AppError::Conflict("Provider name already exists".to_string());
        }
        if is_unique && constraint.contains("sync_provider_one_enabled_writer") {
            return AppError::Conflict(
                "Domain already has an enabled independent writer".to_string(),
            );
        }
        if is_unique && constraint.contains("sync_domain_pkey") {
            return AppError::Conflict("Domain identity already exists".to_string());
        }
    }
    // Fall back to the shared classifier so an outage surfaces as 503 and any
    // other unique violation still becomes a 409 instead of a blanket 500.
    classify_sqlx_error_owned(error)
}

fn map_provider_row(row: &sqlx::postgres::PgRow) -> Result<Provider, AppError> {
    let provider_type: String = row.try_get("provider_type")?;
    let provider_type = parse_provider_type(&provider_type)?;

    Ok(Provider {
        id: row.try_get("id")?,
        domain_id: row.try_get("domain_id")?,
        name: row.try_get("name")?,
        provider_type,
        config: row.try_get("config")?,
        is_enabled: row.try_get("is_enabled")?,
    })
}

fn parse_provider_type(value: &str) -> Result<ProviderType, AppError> {
    match value {
        "netbox" => Ok(ProviderType::Netbox),
        "custom" => Ok(ProviderType::Custom),
        other => Err(AppError::Validation(format!(
            "Unknown provider type '{}'",
            other
        ))),
    }
}

fn provider_type_to_string(value: &ProviderType) -> &'static str {
    match value {
        ProviderType::Netbox => "netbox",
        ProviderType::Custom => "custom",
    }
}

fn sanitize_and_extract_secret_commands(
    config: Value,
) -> Result<(Value, Vec<ProviderSecretCommand>), AppError> {
    let Value::Object(mut map) = config else {
        return Err(AppError::Validation(
            "Provider config must be a JSON object".to_string(),
        ));
    };

    let mut commands = Vec::new();
    if let Some(command) =
        extract_secret_command(&mut map, SYNC_PROVIDER_FIELD_KEY_API_TOKEN, "api_token")?
    {
        commands.push(command);
    }
    if let Some(command) = extract_secret_command(
        &mut map,
        SYNC_PROVIDER_FIELD_KEY_WEBHOOK_SECRET,
        "webhook_secret",
    )? {
        commands.push(command);
    }

    Ok((Value::Object(map), commands))
}

fn extract_secret_command(
    map: &mut Map<String, Value>,
    key: &'static str,
    label: &'static str,
) -> Result<Option<ProviderSecretCommand>, AppError> {
    let Some(raw_value) = map.remove(key) else {
        return Ok(None);
    };

    match raw_value {
        Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            Ok(Some(ProviderSecretCommand::Set {
                field_key: key,
                value: trimmed.to_string(),
            }))
        }
        Value::Null => Ok(Some(ProviderSecretCommand::Clear { field_key: key })),
        _ => Err(AppError::Validation(format!(
            "Provider config {label} must be a string or null",
        ))),
    }
}

// No "loose"/fallback extraction: provider configs must be sanitized on write.
