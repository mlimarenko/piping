use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, header},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::sources::source_policy_target;
use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, connection_target_visibility_for_request_policies,
};
use crate::api::middleware::auth::reauthenticate_observer;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::api::sync_helpers::observe_bound_selection_source;
use crate::app::AppState;
use crate::contexts::sync::domain::{
    MappingConfigDocument, MappingConfigurationStatus, MappingRef, Provider, SYNC_PROVIDER_CONSUMER_TYPE,
    SYNC_PROVIDER_FIELD_KEY_API_TOKEN,
};
use crate::contexts::sync::infrastructure::persistence::local_inventory_target::bound_preview::{
    BoundPreviewRead, BoundPreviewRow, project, validate_rule,
};
use crate::contexts::sync::infrastructure::persistence::repositories::mapping_configuration_repository::{
    MappingConfigurationScope, SqlxMappingConfigurationRepository,
};
use crate::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, SqlxProviderRepository,
};
use piping_inventory_domain::access_control::domain::{Action, Policy, ResourceType, VisibilityPredicate};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::secrets::infrastructure::persistence::repositories::secret_repository::SqlxSecretRepository;
use piping_inventory_domain::shared::request_context::{ApiTokenScopeContext, RequestContext};
use sqlx::{PgConnection, Postgres, Transaction};

#[derive(Deserialize)]
pub(crate) struct BoundPreviewQuery {
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum PreviewScope {
    VisibleBoundVirtualMachines,
}

#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct BoundPreviewResponse {
    scope: PreviewScope,
    mapping_version: String,
    items: Vec<BoundPreviewRow>,
    /// Number of visible bound VM decisions, not the source record count.
    total: usize,
    limit: usize,
    offset: usize,
}

/// Observe selection for bound and readable virtual machines in one saved rule.
/// This response never authorizes an apply or attests a source census.
#[utoipa::path(
    post,
    path = "/api/v1/sync/mapping-configurations/{id}/selection-preview",
    tag = "mapping-specs",
    params(
        ("id" = String, Path, description = "Exact '<logical_id>:<version_id>' mapping version"),
        ("limit" = Option<usize>, Query, description = "Maximum visible VM decisions to return"),
        ("offset" = Option<usize>, Query, description = "Visible VM decisions to skip"),
    ),
    responses(
        (status = 200, description = "Selection observation for visible bound VMs", body = BoundPreviewResponse),
        (status = "4XX", description = "Preview refused or stale", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Preview observation unavailable", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub(crate) async fn preview_bound_selection(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<BoundPreviewQuery>,
) -> Response {
    let request = build_request_context(&request_id, Some(auth_context), &headers);
    match preview(&state, &request, &headers, &id, query).await {
        Ok(page) => ([(header::CACHE_CONTROL, "no-store")], Json(page)).into_response(),
        Err(error) => handle_app_error(error),
    }
}

async fn preview(
    state: &AppState,
    request: &RequestContext,
    headers: &HeaderMap,
    id: &str,
    query: BoundPreviewQuery,
) -> Result<BoundPreviewResponse, AppError> {
    let reference = MappingRef::parse(id)?;
    let (mut tx, actor, policies) = authorization_snapshot(state, request, headers).await?;
    let (document, provider) = admit_version(state, &mut tx, &actor, &policies, reference).await?;
    let rule = validate_rule(&document)?;
    tx.rollback().await?;

    // Even a failed observation must not answer under the pre-I/O permissions.
    let observation =
        observe_bound_selection_source(state, &provider, &document, rule.source.clone()).await;
    let (mut tx, actor, policies) = authorization_snapshot(state, request, headers).await?;
    let (checked, current_provider) =
        admit_version(state, &mut tx, &actor, &policies, reference).await?;
    ensure_current_document(Some(&checked), &document)?;
    if current_provider.provider_type != provider.provider_type
        || current_provider.config != provider.config
    {
        return Err(stale());
    }
    let (observed, credential) = observation.map_err(safe_observation_error)?;
    let current_credential = SqlxSecretRepository::read_consumer_credential_on(
        &mut tx,
        SYNC_PROVIDER_CONSUMER_TYPE,
        current_provider.id,
        SYNC_PROVIDER_FIELD_KEY_API_TOKEN,
    )
    .await
    .map_err(safe_observation_error)?;
    if !current_credential.is_some_and(|current| {
        current.secret_id() == credential.secret_id
            && current.revision() == credential.revision.as_str()
    }) {
        return Err(stale());
    }

    let mut host = HostVisibility::from_decision(
        connection_target_visibility_for_request_policies(state, &actor, &policies)?,
    );
    let policy = InventoryReadPolicyContext::for_request_policies(state, &actor, policies.clone())?;
    let vm = resolve_inventory_type_read_predicate(
        state,
        &actor,
        &policy,
        &mut host,
        "virtualization.virtualmachine",
    )
    .await?;
    let cluster = if rule.cluster.is_some() {
        resolve_inventory_type_read_predicate(
            state,
            &actor,
            &policy,
            &mut host,
            "virtualization.cluster",
        )
        .await?
    } else {
        VisibilityPredicate::Never
    };

    let access = BoundPreviewRead {
        vm: &vm,
        cluster: &cluster,
        actor: &actor,
        policy: &state.services.policy_evaluation,
        policies: &policies,
    };
    let mut rows = project(&mut tx, &rule, &observed, &access).await?;
    tx.rollback().await?;
    ensure_current_document(
        state
            .repositories
            .sync_mapping_configurations
            .get_document(reference.logical_id, reference.version_id)
            .await?
            .as_ref(),
        &document,
    )?;

    rows.sort_unstable_by_key(|row| row.local_id);
    let total = rows.len();
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let offset = query.offset.unwrap_or(0);
    Ok(BoundPreviewResponse {
        scope: PreviewScope::VisibleBoundVirtualMachines,
        mapping_version: reference.to_wire(),
        items: rows.into_iter().skip(offset).take(limit).collect(),
        total,
        limit,
        offset,
    })
}

async fn authorization_snapshot<'a>(
    state: &'a AppState,
    request: &RequestContext,
    headers: &HeaderMap,
) -> Result<(Transaction<'a, Postgres>, RequestContext, Vec<Policy>), AppError> {
    let denied = || AppError::Auth("AUTH_REQUIRED".into());
    let mut actor = match request.auth_method.as_str() {
        "api_token" => request.clone(),
        "session" | "oidc" => {
            let auth = reauthenticate_observer(state, headers).await?;
            if auth.user_id != request.user_id || auth.api_token_id.is_some() {
                return Err(denied());
            }
            build_request_context(
                &RequestId(request.correlation_id.clone()),
                Some(Extension(auth)),
                headers,
            )
        }
        _ => return Err(denied()),
    };
    let mut tx = state.db_pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    if actor.auth_method == "api_token" {
        // Middleware already validated possession; the snapshot must use the
        // current token without writing last-used metadata again.
        let token_id = actor
            .api_token_id
            .as_deref()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(denied)?;
        let user_id = actor.require_authenticated_user_id()?;
        let token = state
            .services
            .user_api_tokens
            .ensure_current_by_id_on_connection(&mut tx, token_id, user_id, chrono::Utc::now())
            .await?;
        actor.api_token_scopes = token
            .scopes
            .iter()
            .map(ApiTokenScopeContext::from)
            .collect();
        actor.api_token_scope_resource_override = None;
    }
    let policies = state
        .services
        .access_control
        .load_current_request_policies(&mut tx, &actor)
        .await?
        .ok_or_else(denied)?;
    state
        .services
        .policy_evaluation
        .ensure_inventory_collection_access_with_policies(&actor, Action::Execute, &policies)?;
    Ok((tx, actor, policies))
}

async fn admit_version(
    state: &AppState,
    connection: &mut PgConnection,
    actor: &RequestContext,
    policies: &[Policy],
    reference: MappingRef,
) -> Result<(MappingConfigDocument, Provider), AppError> {
    let addresses = SqlxMappingConfigurationRepository::source_addresses_on(
        connection,
        MappingConfigurationScope {
            logical_id: Some(reference.logical_id),
            version_id: Some(reference.version_id),
            ..Default::default()
        },
    )
    .await?;
    let [(provider_id, domain_id)] = addresses.as_slice() else {
        return Err(version_not_found());
    };
    let (resource, attributes) = source_policy_target(*provider_id, Some(*domain_id));
    let policy = &state.services.policy_evaluation;
    policy
        .ensure_access_with_policies(
            actor,
            Action::Read,
            ResourceType::Inventory,
            Some(&resource),
            attributes.as_ref(),
            policies,
        )
        .map_err(|error| match error {
            AppError::Forbidden(_) => version_not_found(),
            other => other,
        })?;
    policy.ensure_access_with_policies(
        actor,
        Action::Execute,
        ResourceType::Inventory,
        Some(&resource),
        attributes.as_ref(),
        policies,
    )?;
    let document = SqlxMappingConfigurationRepository::read_document_on(connection, reference)
        .await?
        .filter(|doc| {
            doc.status == MappingConfigurationStatus::Active
                && doc.retired_at.is_none()
                && doc.source_provider_id == *provider_id
                && doc.source_domain_id == *domain_id
        })
        .ok_or_else(stale)?;
    let provider = SqlxProviderRepository::read_provider_on(connection, *provider_id)
        .await?
        .filter(|source| source.is_enabled && source.domain_id == *domain_id)
        .ok_or_else(stale)?;
    Ok((document, provider))
}

fn version_not_found() -> AppError {
    AppError::NotFound("Mapping configuration version not found".into())
}

fn ensure_current_document(
    current: Option<&MappingConfigDocument>,
    pinned: &MappingConfigDocument,
) -> Result<(), AppError> {
    if current.is_some_and(|current| {
        current.status == MappingConfigurationStatus::Active
            && current.retired_at.is_none()
            && current.reference == pinned.reference
            && current.source_provider_id == pinned.source_provider_id
            && current.source_domain_id == pinned.source_domain_id
            && current.content_digest() == pinned.content_digest()
    }) {
        Ok(())
    } else {
        Err(stale())
    }
}

fn stale() -> AppError {
    AppError::Conflict("sync.bound_preview:stale".into())
}

fn safe_observation_error(error: AppError) -> AppError {
    match error {
        AppError::Validation(_) | AppError::NotFound(_) | AppError::MissingSecret(_) => {
            AppError::Validation("sync.bound_preview:unsupported_observation".into())
        }
        _ => AppError::External("sync.bound_preview:observation_unavailable".into()),
    }
}
