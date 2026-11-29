use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::error_mapping::build_error_response;
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::sources::ensure_source_resource;
use crate::api::sync_helpers::build_inventory_pull_runner;
use crate::app::AppState;
use crate::contexts::sync::domain::{
    MappingConfigurationStatus, MappingRef, Provider, ProviderType, SyncJob, SyncRunCensus,
    SyncRunCoverage,
};
use crate::contexts::sync::infrastructure::persistence::{
    MappingConfigurationRepository, SyncJobRepository,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::request_context::RequestContext;

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CreateSyncJobRequest {
    pub provider_id: String,
    pub mapping_version: String,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SyncJobListQuery {
    pub provider_id: String,
    /// Page size, from 1 through 100. Defaults to 50.
    pub limit: Option<i64>,
    /// Non-negative starting index. Defaults to 0.
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncJobListItem {
    pub id: String,
    pub mapping_version: String,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncJobListResponse {
    pub items: Vec<SyncJobListItem>,
    pub total: i64,
    pub limit: i64,
    pub offset: i64,
}

/// List the jobs of one provider, newest UUIDv7 first.
#[utoipa::path(
    get,
    path = "/api/v1/sync/jobs",
    tag = "sync-jobs",
    params(SyncJobListQuery),
    responses(
        (status = 200, description = "Sync job page", body = SyncJobListResponse),
        (status = 400, description = "Invalid query", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Provider not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync job request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_sync_jobs(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_job_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let query = match axum::extract::Query::<SyncJobListQuery>::try_from_uri(&uri) {
        Ok(axum::extract::Query(query)) => query,
        Err(error) => return handle_app_error(AppError::Validation(error.to_string())),
    };
    let provider_id = match Uuid::parse_str(&query.provider_id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(AppError::ValidationUuid(error)),
    };
    let limit = query.limit.unwrap_or(50);
    let offset = query.offset.unwrap_or(0);
    if !(1..=100).contains(&limit) || offset < 0 {
        return handle_app_error(AppError::Validation("Invalid pagination".into()));
    }
    if let Err(error) = load_readable_job_source(&state, &request_context, provider_id).await {
        return handle_app_error(error);
    }
    match state
        .repositories
        .sync_jobs
        .list_for_provider(provider_id, limit, offset)
        .await
    {
        Ok(Some(page)) => Json(SyncJobListResponse {
            items: page
                .items
                .into_iter()
                .map(|job| SyncJobListItem {
                    id: job.id.to_string(),
                    mapping_version: job.mapping_version,
                    status: job.status,
                    started_at: job.started_at.map(|value| value.to_rfc3339()),
                    finished_at: job.finished_at.map(|value| value.to_rfc3339()),
                })
                .collect(),
            total: page.total,
            limit,
            offset,
        })
        .into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Provider not found".into())),
        Err(error) => handle_app_error(error),
    }
}

/// What one response can say about the census of a run's area.
///
/// The field is present exactly when the caller may see run evidence, so an
/// absent `census` never means "no observation": [`CensusEvidenceState`] carries
/// the difference between a confirmed observation, none at all, and evidence
/// that could not be read for this response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RunCensusEvidence {
    pub state: CensusEvidenceState,
    /// The confirmed observation, present exactly when `state` is `confirmed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<SyncRunCensus>,
}

/// How much the census field of one response proves.
#[derive(Debug, Clone, Copy, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CensusEvidenceState {
    /// A confirmed full observation is carried in `observation`.
    Confirmed,
    /// The receipts were read and no run of the area proves a census.
    None,
    /// The receipts could not be read for this response; nothing is asserted.
    Unavailable,
}

impl RunCensusEvidence {
    fn confirmed(observation: SyncRunCensus) -> Self {
        Self {
            state: CensusEvidenceState::Confirmed,
            observation: Some(observation),
        }
    }

    fn none() -> Self {
        Self {
            state: CensusEvidenceState::None,
            observation: None,
        }
    }

    fn unavailable() -> Self {
        Self {
            state: CensusEvidenceState::Unavailable,
            observation: None,
        }
    }
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncJobResponse {
    pub id: String,
    pub provider_id: String,
    pub mapping_version: String,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub stats: serde_json::Value,
    /// How complete this run's read was, projected from the live-traversal
    /// receipt it persisted. Absent when this caller holds no collection-wide
    /// inventory read, so one provider's run evidence is never disclosed
    /// through a narrower grant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<SyncRunCoverage>,
    /// This area's last confirmed full observation and, when one exists, the
    /// page and record counts that read proved. Absent when this caller holds no
    /// collection-wide inventory read; its state distinguishes a confirmed
    /// observation, none, and evidence that could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub census: Option<RunCensusEvidence>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct SyncJobReportResponse {
    pub id: String,
    pub status: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub stats: serde_json::Value,
    /// How complete this run's read was, projected from the live-traversal
    /// receipt it persisted. Absent when this caller holds no collection-wide
    /// inventory read, so one provider's run evidence is never disclosed
    /// through a narrower grant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<SyncRunCoverage>,
    /// This area's last confirmed full observation and, when one exists, the
    /// page and record counts that read proved. Absent when this caller holds no
    /// collection-wide inventory read; its state distinguishes a confirmed
    /// observation, none, and evidence that could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub census: Option<RunCensusEvidence>,
}

/// Coarse Inventory gate; it does not authorize a particular job's source.
pub(crate) async fn ensure_job_read(
    state: &AppState,
    context: &RequestContext,
) -> Result<(), AppError> {
    ensure_access(state, context, Action::Read, ResourceType::Inventory).await
}

/// After the collection gate, resolve the persisted source before reading its jobs.
pub(super) async fn load_readable_job_source(
    state: &AppState,
    context: &RequestContext,
    provider_id: Uuid,
) -> Result<Provider, AppError> {
    let provider = state
        .services
        .source_service
        .get_source(provider_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Provider not found".into()))?;
    ensure_source_resource(
        state,
        context,
        provider.id,
        Action::Read,
        Some(provider.domain_id),
    )
    .await?;
    Ok(provider)
}

async fn read_sync_job(
    state: &AppState,
    context: &RequestContext,
    job_id: &str,
) -> Result<SyncJob, AppError> {
    ensure_job_read(state, context).await?;
    let job_id = Uuid::parse_str(job_id).map_err(AppError::ValidationUuid)?;
    let job = state
        .services
        .sync_queries
        .get_job(job_id)
        .await?
        .ok_or_else(|| AppError::NotFound("Sync job not found".into()))?;
    load_readable_job_source(state, context, job.provider_id).await?;
    Ok(job)
}

/// The run evidence this caller may see for one run.
///
/// A run's coverage and census are read evidence for the provider it
/// synchronises, so they are published only to a caller who can read the
/// inventory collection as a whole. An object-scoped or partial inventory grant
/// does not reach them: the canonical global-inventory guard decides, and a
/// refusal withholds both fields instead of widening the grant.
///
/// This gate does not replace the address check on the job's persisted source:
/// the collection check carries no source attributes.
async fn run_evidence(
    state: &AppState,
    request_context: &RequestContext,
    job: &SyncJob,
) -> Result<(Option<SyncRunCoverage>, Option<RunCensusEvidence>), AppError> {
    if crate::api::permission_helpers::ensure_inventory_collection_access(
        state,
        request_context,
        Action::Read,
    )
    .await
    .is_err()
    {
        return Ok((None, None));
    }
    let coverage = SyncRunCoverage::from_job(job);
    let census = match latest_census(state, job).await? {
        CensusLookup::Confirmed(observation) => RunCensusEvidence::confirmed(observation),
        CensusLookup::None => RunCensusEvidence::none(),
        CensusLookup::Unavailable => RunCensusEvidence::unavailable(),
    };
    Ok((Some(coverage), Some(census)))
}

/// What the area's receipts prove about its last full observation.
enum CensusLookup {
    Confirmed(SyncRunCensus),
    /// Every qualifying receipt of the area was read and none proves one.
    None,
    /// A bounded window was saturated without proving an observation, so
    /// absence is not asserted.
    Unavailable,
}

/// The last confirmed full observation of one run's area.
///
/// Candidates are the newest qualifying receipts of the area, ordered by
/// observation time, and the canonical typed projection decides which one proves
/// a census. Once the collector writes counted receipts the newest candidate
/// always proves one; the window only has to skip corrupted or manually written
/// receipts. A saturated window without a proven observation is reported as
/// unavailable, never as "no census", and a lookup error is returned to the
/// caller.
async fn latest_census(state: &AppState, job: &SyncJob) -> Result<CensusLookup, AppError> {
    const CANDIDATES: usize = 32;
    let batch = state
        .repositories
        .sync_jobs
        .confirmed_census_candidates(job.provider_id, &job.mapping_version, CANDIDATES as i64)
        .await?;
    if let Some(observation) = batch.jobs.iter().find_map(SyncRunCensus::from_job) {
        return Ok(CensusLookup::Confirmed(observation));
    }
    Ok(if batch.scanned < CANDIDATES {
        CensusLookup::None
    } else {
        CensusLookup::Unavailable
    })
}

/// The run statistics as published on the wire.
///
/// The persisted receipt and the per-entity measurements keep their counts, but
/// they are published only through the typed census. A caller whose read is
/// refused never receives them through the raw statistics, and a client that
/// reads `stats.origin.receipt` keeps the shape it already had.
pub(crate) fn published_stats(mut stats: serde_json::Value) -> serde_json::Value {
    if let Some(object) = stats.as_object_mut() {
        object.remove("entities_extracted");
        object.remove("entities_committed");
    }
    if let Some(receipt) = stats
        .get_mut("origin")
        .and_then(|origin| origin.get_mut("receipt"))
        .and_then(serde_json::Value::as_object_mut)
    {
        receipt.remove("counts");
    }
    stats
}

/// The run statistics a caller denied the source's read may see: none.
///
/// This is an allowlist of zero fields, not a removal list: the refusal branch
/// returns the committed run's identity and status only, so no present or
/// future statistics field can disclose the read's completeness, its withheld
/// namespaces or its reconciliation counts through it.
fn denied_run_stats() -> serde_json::Value {
    serde_json::json!({})
}

/// Start a sync job.
#[utoipa::path(
    post,
    path = "/api/v1/sync/jobs",
    tag = "sync-jobs",
    request_body = CreateSyncJobRequest,
    responses(
        (status = 200, description = "Sync job created", body = SyncJobResponse),
        (status = 400, description = "Sync job create request was invalid", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Provider not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync job create failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 422, description = "Unprocessable entity", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_sync_job(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CreateSyncJobRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(
        &state,
        &request_context,
        Action::Execute,
        ResourceType::Inventory,
    )
    .await
    {
        return handle_app_error(error);
    }
    let provider_id = match Uuid::parse_str(&payload.provider_id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(AppError::ValidationUuid(error)),
    };

    let service = state.services.sync_queries.clone();
    let provider = match service.get_provider(provider_id).await {
        Ok(Some(provider)) => provider,
        Ok(None) => return handle_app_error(AppError::NotFound("Provider not found".to_string())),
        Err(error) => return map_error(error),
    };
    if !provider.is_enabled {
        return handle_app_error(AppError::Validation(format!(
            "Provider '{}' is disabled",
            provider.name
        )));
    }

    // Custom providers do not support automated sync; use the manual import API.
    if provider.provider_type == ProviderType::Custom {
        return build_error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            "custom providers do not support automated sync yet; use manual import API",
            "VALIDATION_ERROR",
        );
    }

    // `mapping_version` is the immutable `<logical_uuid>:<version>` reference
    // of a mapping configuration; there is no free-form legacy version.
    let reference = match MappingRef::parse(&payload.mapping_version) {
        Ok(reference) => reference,
        Err(error) => return handle_app_error(error),
    };
    let mapping_version = reference.to_wire();
    let document = match state
        .repositories
        .sync_mapping_configurations
        .get_document(reference.logical_id, reference.version_id)
        .await
    {
        Ok(Some(document)) => document,
        Ok(None) => {
            return handle_app_error(AppError::NotFound("Mapping configuration not found".into()));
        }
        Err(error) => return handle_app_error(error),
    };
    if document.source_provider_id != provider_id
        || document.status != MappingConfigurationStatus::Active
    {
        return handle_app_error(AppError::Validation(
            "An active mapping configuration owned by this source is required".into(),
        ));
    }
    if let Err(error) = document.target_sync_request().ensure_supported() {
        return handle_app_error(error);
    }

    let runner = match build_inventory_pull_runner(&state, &provider).await {
        Ok(runner) => runner,
        Err(error) => return map_error(error),
    };

    // Run the pull on a detached task and await its handle.
    //
    // The work used to run inline in the request future. Axum drops that future
    // when the client goes away (a closed browser tab is enough), which cancels
    // the sync mid-flight: neither `complete()` nor `fail()` executes, so the
    // `sync_job` row stays `running` forever — the UI filters on exactly that
    // status — and the Redis lock is never released either. Dropping a
    // `JoinHandle` does NOT cancel its task, so awaiting it here keeps the
    // response contract identical while making the job always reach a terminal
    // state.
    //
    // The request context travels with the job: the writer re-checks this
    // caller's current inventory-execute grant and, for reference reads, object
    // READ with persisted attributes, instead of treating the provider lease as
    // user authorization.
    let visibility_context = request_context.clone();
    let sync_task = tokio::spawn(async move {
        runner
            .run_pull(provider_id, &mapping_version, request_context)
            .await
    });
    let outcome = match sync_task.await {
        Ok(outcome) => outcome,
        Err(join_error) => Err(AppError::Internal(format!(
            "sync task failed to run to completion: {join_error}"
        ))),
    };
    match outcome {
        Ok(job) => {
            // The pull may commit for a caller allowed to execute the sync but
            // denied the source's own read: the addressed GET refuses that
            // source, so the write endpoint must not publish its coverage or
            // census either. The committed job id is still returned.
            let source_readable =
                load_readable_job_source(&state, &visibility_context, job.provider_id)
                    .await
                    .is_ok();
            let (coverage, census) = if !source_readable {
                (None, None)
            } else {
                match run_evidence(&state, &visibility_context, &job).await {
                    Ok(evidence) => evidence,
                    // The pull already committed. Reporting an error here would
                    // hide the written job id and invite a duplicate retry, so
                    // only the census is withheld; coverage needs no database and
                    // the caller still receives the committed job.
                    Err(_) => (
                        Some(SyncRunCoverage::from_job(&job)),
                        Some(RunCensusEvidence::unavailable()),
                    ),
                }
            };
            let stats = if source_readable {
                published_stats(job.stats)
            } else {
                denied_run_stats()
            };
            (
                StatusCode::OK,
                Json(SyncJobResponse {
                    id: job.id.to_string(),
                    provider_id: job.provider_id.to_string(),
                    mapping_version: job.mapping_version,
                    status: format!("{:?}", job.status).to_lowercase(),
                    started_at: job
                        .started_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    finished_at: job
                        .finished_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    stats,
                    coverage,
                    census,
                }),
            )
                .into_response()
        }
        Err(error) => map_error(error),
    }
}

/// Get a sync job.
#[utoipa::path(
    get,
    path = "/api/v1/sync/jobs/{id}",
    tag = "sync-jobs",
    params(
        ("id" = String, Path, description = "Sync job id"),
    ),
    responses(
        (status = 200, description = "Sync job", body = SyncJobResponse),
        (status = 400, description = "Sync job id was invalid", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory or source access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Sync job not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync job request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_sync_job(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    match read_sync_job(&state, &request_context, &job_id).await {
        Ok(job) => {
            let (coverage, census) = match run_evidence(&state, &request_context, &job).await {
                Ok(evidence) => evidence,
                Err(error) => return handle_app_error(error),
            };
            (
                StatusCode::OK,
                Json(SyncJobResponse {
                    id: job.id.to_string(),
                    provider_id: job.provider_id.to_string(),
                    mapping_version: job.mapping_version,
                    status: format!("{:?}", job.status).to_lowercase(),
                    started_at: job
                        .started_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    finished_at: job
                        .finished_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    stats: published_stats(job.stats),
                    coverage,
                    census,
                }),
            )
                .into_response()
        }
        Err(error) => map_error(error),
    }
}

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct LatestSyncJobQuery {
    pub provider_id: String,
}

/// Get the latest sync job for a provider, bounded to one row.
#[utoipa::path(
    get,
    path = "/api/v1/sync/jobs/latest",
    tag = "sync-jobs",
    params(LatestSyncJobQuery),
    responses(
        (status = 200, description = "Latest sync job", body = SyncJobReportResponse),
        (status = 400, description = "Provider id was invalid", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "No sync job for provider", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync job request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_latest_sync_job(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<LatestSyncJobQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_job_read(&state, &request_context).await {
        return handle_app_error(error);
    }
    let provider_id = match Uuid::parse_str(&query.provider_id) {
        Ok(value) => value,
        Err(error) => return handle_app_error(AppError::ValidationUuid(error)),
    };
    if let Err(error) = load_readable_job_source(&state, &request_context, provider_id).await {
        return handle_app_error(error);
    }

    match state
        .repositories
        .sync_jobs
        .latest_for_provider(provider_id)
        .await
    {
        Ok(Some(job)) => {
            let (coverage, census) = match run_evidence(&state, &request_context, &job).await {
                Ok(evidence) => evidence,
                Err(error) => return handle_app_error(error),
            };
            (
                StatusCode::OK,
                Json(SyncJobReportResponse {
                    id: job.id.to_string(),
                    status: format!("{:?}", job.status).to_lowercase(),
                    started_at: job
                        .started_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    finished_at: job
                        .finished_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    stats: published_stats(job.stats),
                    coverage,
                    census,
                }),
            )
                .into_response()
        }
        Ok(None) => handle_app_error(AppError::NotFound("No sync job for provider".to_string())),
        Err(error) => map_error(error),
    }
}

/// Get a sync job's report.
#[utoipa::path(
    get,
    path = "/api/v1/sync/jobs/{id}/report",
    tag = "sync-jobs",
    params(
        ("id" = String, Path, description = "Sync job id"),
    ),
    responses(
        (status = 200, description = "Sync job report", body = SyncJobReportResponse),
        (status = 400, description = "Sync job id was invalid", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Inventory or source access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Sync job not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Sync job report request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_sync_job_report(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(job_id): Path<String>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    match read_sync_job(&state, &request_context, &job_id).await {
        Ok(job) => {
            let (coverage, census) = match run_evidence(&state, &request_context, &job).await {
                Ok(evidence) => evidence,
                Err(error) => return handle_app_error(error),
            };
            (
                StatusCode::OK,
                Json(SyncJobReportResponse {
                    id: job.id.to_string(),
                    status: format!("{:?}", job.status).to_lowercase(),
                    started_at: job
                        .started_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    finished_at: job
                        .finished_at
                        .map(|value: chrono::DateTime<chrono::Utc>| value.to_rfc3339()),
                    stats: published_stats(job.stats),
                    coverage,
                    census,
                }),
            )
                .into_response()
        }
        Err(error) => map_error(error),
    }
}

fn map_error(error: AppError) -> axum::response::Response {
    handle_app_error(error)
}
