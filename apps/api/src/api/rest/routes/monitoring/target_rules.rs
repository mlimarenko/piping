//! Monitoring target rules: CRUD, draft preview and per-field explain.
//!
//! A rule is one canonical [`TargetRuleMatch`] plus an ordered profile set; it
//! never writes a manual profile assignment. The draft preview and the
//! write-time zero-match guard both resolve the caller's *visible* discovery
//! fleet through the coverage snapshot owner
//! (`super::coverage::scan_monitoring_candidates`), so the matched count is
//! exactly the inventory the caller may see and the draft profile expansion
//! runs through the same assignment predicate and target builder as the saved
//! rule.
//!
//! ## Actor-relative zero-match check
//!
//! A rule that matches no host visible to the acting caller is refused with
//! `400 VALIDATION_ERROR` unless the request carries `allow_empty`. The verdict
//! is taken at request time against that caller's `Read × CONNECTION_TARGET`
//! visibility: another caller may see other hosts, and an inventory sync after
//! the check can change the match set. The write that follows is atomic, but
//! the check is not a durable promise about future inventory, and a
//! write-only caller with no visible host must opt in explicitly.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::coverage::{begin_monitoring_snapshot, scan_monitoring_candidates};
use super::discovery::{
    DiscoveryRequestOptions, ServiceDiscoveryQuery, build_discovered_targets_for_scrape_bounded,
    scrape_target_block,
};
use super::profiles::{ProfileWithItems, fetch_profiles_with_items, profile_item_assignment};
use super::{ensure_monitoring_config_read, ensure_monitoring_config_write};

use crate::api::connection_target_visibility::resolve_discovery_visibility;
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_monitoring::application::coverage::CoverageReason;
use piping_monitoring::application::read_model::effective_profile_assignments_for_host;
use piping_monitoring::domain::target_rule::{
    RuleSource, TargetRuleFieldMatch, TargetRuleMatch,
};
use piping_monitoring::infrastructure::persistence::{
    self as monitoring_persistence, ProfileAssignment, TargetRuleRecord,
};
use piping_inventory_domain::access_control::domain::Action;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::DiscoveryVisibility;
use piping_inventory_domain::shared::pagination::normalize_page;
use piping_inventory_domain::shared::request_context::RequestContext;

const TARGET_RULE_NOT_FOUND: &str = "Monitoring target rule not found";
const HOST_NOT_FOUND: &str = "Host not found";
const UNKNOWN_PROFILE: &str = "monitoring target rule references an unknown profile";
const ZERO_MATCH_REFUSED: &str = "Monitoring target rule matches no host visible to this caller; set allow_empty to save it anyway";

// ===========================================================================
// DTOs
// ===========================================================================

/// Draft body shared by the write and preview contracts.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TargetRuleDraftRequest {
    /// Canonical rule predicate: exactly the `kind`, `platform`, `tag_ids`,
    /// `role_id`, `site_id`, `tenant_id` and `status` keys. Any other key, a
    /// non-array field or an invalid canonical value is rejected with 400.
    #[serde(rename = "match")]
    pub match_: Value,
    pub enabled: bool,
    /// Ordered profile set; the request order becomes the stored order.
    pub profile_ids: Vec<Uuid>,
}

/// Write body: the draft plus the explicit zero-match opt-in.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct TargetRuleWriteRequest {
    /// Canonical rule predicate: exactly the `kind`, `platform`, `tag_ids`,
    /// `role_id`, `site_id`, `tenant_id` and `status` keys. Any other key, a
    /// non-array field or an invalid canonical value is rejected with 400.
    #[serde(rename = "match")]
    pub match_: Value,
    pub enabled: bool,
    /// Ordered profile set; the request order becomes the stored order.
    pub profile_ids: Vec<Uuid>,
    /// Save even when the rule matches no host visible to this caller.
    #[serde(default)]
    pub allow_empty: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TargetRuleResponse {
    pub id: Uuid,
    /// Stored predicate in canonical form: only constrained fields, canonical
    /// values, stable field order.
    pub canonical_match: Value,
    pub enabled: bool,
    /// Profile ids in stored order. Child association ids stay internal.
    pub profile_ids: Vec<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TargetRuleListResponse {
    pub items: Vec<TargetRuleResponse>,
    pub total: usize,
    pub limit: u32,
    pub offset: u32,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TargetRuleListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TargetRuleExplainField {
    /// Canonical match key.
    pub field: String,
    /// Canonical rule values the host actually carries.
    pub matched_values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TargetRuleExplain {
    /// Only constrained fields with a non-empty intersection, in canonical key
    /// order. An absent host fact never contributes a value.
    pub fields: Vec<TargetRuleExplainField>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TargetRulePreviewHost {
    pub host_id: Uuid,
    pub host_name: String,
    /// Candidate kind: `device`, `virtual_machine` or `service`.
    pub kind: String,
    pub status: Option<String>,
    /// Whether the rule predicate matched this visible host.
    pub matched: bool,
    /// Whether the SD status allow-lists keep the host, i.e. whether it can
    /// emit targets at all.
    pub scrape_eligible: bool,
    /// Canonical exclusion reason: `status_filtered`, `site_status_filtered`,
    /// `disabled_assignment` (the draft rule is disabled), `no_target` or
    /// `no_metrics_port` (an addressable service whose assignment declares no
    /// metrics port).
    pub reason: Option<String>,
    /// Materialized targets before collector grouping/deduplication; always 0
    /// outside the eligible set. Distinct profile items remain additive.
    pub target_count: usize,
    pub targets: Vec<String>,
    pub explain: TargetRuleExplain,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct TargetRulePreviewResponse {
    /// Stored predicate in canonical form.
    pub canonical_match: Value,
    /// Exact count of visible inventory hosts the rule matches, including hosts
    /// the status allow-lists exclude.
    pub matched_host_count: usize,
    /// Matched hosts the status allow-lists keep.
    pub scrape_eligible_host_count: usize,
    /// Exact materialized-target count of the enabled draft profiles over the
    /// eligible matched hosts, before collector grouping/deduplication.
    /// Never a per-page or truncated total.
    pub target_count: usize,
    /// Matched hosts (not only eligible ones), in discovery order, paged by
    /// `limit`/`offset`.
    pub hosts: Vec<TargetRulePreviewHost>,
    pub limit: u32,
    pub offset: u32,
    /// More matched hosts exist after this page.
    pub has_more: bool,
    /// Candidate hosts this request was allowed to scan. Exceeding the budget
    /// fails the whole request.
    pub scan_limit: u32,
    /// Materialized-target ceiling of the whole request.
    pub target_budget: usize,
}

#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct TargetRulePreviewQuery {
    /// Restrict the evaluation to one visible host, for a single-host explain.
    /// An invisible and a nonexistent id answer the same 404.
    pub host_id: Option<Uuid>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

// ===========================================================================
// Draft validation and evaluation
// ===========================================================================

/// Validated draft rule: the canonical predicate plus the profile set.
struct TargetRuleDraft {
    match_: TargetRuleMatch,
    enabled: bool,
    profile_ids: Vec<Uuid>,
}

impl TargetRuleDraft {
    fn from_parts(
        match_value: &Value,
        enabled: bool,
        profile_ids: Vec<Uuid>,
    ) -> Result<Self, AppError> {
        Ok(Self {
            match_: TargetRuleMatch::parse(match_value)?,
            enabled,
            profile_ids,
        })
    }

    /// Apply the same profile-set invariant to preview and persistence writes.
    fn validate_profile_set(&self) -> Result<(), AppError> {
        monitoring_persistence::validated_profile_set(&self.profile_ids).map(|_| ())
    }
}

struct TargetRuleHostEvaluation {
    host_id: Uuid,
    host_name: String,
    kind: String,
    status: Option<String>,
    matched: bool,
    scrape_eligible: bool,
    reason: Option<&'static str>,
    targets: Vec<String>,
    explain: Vec<TargetRuleFieldMatch>,
}

#[derive(Default)]
struct TargetRuleEvaluation {
    matched_host_count: usize,
    scrape_eligible_host_count: usize,
    target_count: usize,
    scan_limit: u32,
    target_budget: usize,
    hosts: Vec<TargetRuleHostEvaluation>,
}

/// One evaluation of a draft rule over the caller's visible candidates.
///
/// Preview expands profiles on the candidate snapshot connection. The write-time
/// zero-match guard needs only the matched count, without profiles or host samples.
async fn evaluate_target_rule(
    state: &AppState,
    draft: &TargetRuleDraft,
    expand_targets: bool,
    visibility: Option<&DiscoveryVisibility>,
    host_id: Option<Uuid>,
) -> Result<TargetRuleEvaluation, AppError> {
    let options = DiscoveryRequestOptions::from_query(&ServiceDiscoveryQuery::default(), state)?;
    let mut tx = begin_monitoring_snapshot(state).await?;
    let profiles = if expand_targets {
        Some(
            fetch_profiles_with_items(&mut tx, &draft.profile_ids)
                .await?
                .ok_or_else(|| AppError::Validation(UNKNOWN_PROFILE.to_string()))?,
        )
    } else {
        None
    };
    let snapshot =
        scan_monitoring_candidates(&mut tx, state, &options, host_id, visibility).await?;
    if host_id.is_some() && snapshot.candidates.is_empty() {
        // The scan is already row-visibility filtered, so an invisible host and
        // an absent one are indistinguishable here by construction.
        return Err(AppError::NotFound(HOST_NOT_FOUND.to_string()));
    }

    let assignments = profiles
        .as_deref()
        .map(|profiles| draft_rule_assignments(draft, profiles));
    let collect_hosts = expand_targets;
    let mut evaluation = TargetRuleEvaluation {
        scan_limit: snapshot.scan_limit,
        target_budget: snapshot.target_budget,
        ..TargetRuleEvaluation::default()
    };

    for host in &snapshot.candidates {
        let (matched, explain) = if collect_hosts {
            draft.match_.explain(host)
        } else {
            (draft.match_.matches(host), Vec::new())
        };
        if !matched {
            // A single-host explain still reports the visible host it was asked
            // about: the verdict is false and only intersecting constrained
            // fields appear, so the caller can compare them with the rule.
            if collect_hosts && host_id.is_some() {
                let filtered_reason = snapshot.filtered_reasons.get(&host.host_id).copied();
                evaluation.hosts.push(TargetRuleHostEvaluation {
                    host_id: host.host_id,
                    host_name: host.host_name.clone(),
                    kind: host.kind.clone(),
                    status: host.status.clone(),
                    matched: false,
                    scrape_eligible: filtered_reason.is_none(),
                    reason: filtered_reason.map(CoverageReason::as_str),
                    targets: Vec::new(),
                    explain,
                });
            }
            continue;
        }
        evaluation.matched_host_count += 1;
        let filtered_reason = snapshot.filtered_reasons.get(&host.host_id).copied();
        let scrape_eligible = filtered_reason.is_none();
        if scrape_eligible {
            evaluation.scrape_eligible_host_count += 1;
        }

        let mut targets = Vec::new();
        // Why the draft's own expansion rendered nothing for this candidate, as
        // the render owner decided it: a service names its missing address or
        // declared metrics port, an address row its own closed reason; every
        // host row keeps the generic `no_target`. Rule matching never selects an
        // address row (`TargetRuleMatch::matches` refuses the kind), so this
        // branch explains an address only when an explicit assignment already
        // put one in the fleet.
        let mut target_block = None;
        if scrape_eligible && draft.enabled {
            if let Some(assignments) = assignments.as_deref() {
                let effective = effective_profile_assignments_for_host(host, assignments);
                for assignment in &effective {
                    let scrape = assignment.to_scrape();
                    let remaining = snapshot
                        .target_budget
                        .saturating_sub(evaluation.target_count);
                    let discovered = build_discovered_targets_for_scrape_bounded(
                        host,
                        &scrape,
                        &options,
                        remaining.saturating_add(1),
                    );
                    if discovered.len() > remaining {
                        // A truncated target list would misstate the rule's
                        // scope, so the whole preview fails instead.
                        return Err(AppError::Validation(
                            "Service discovery target budget exceeded".to_string(),
                        ));
                    }
                    if discovered.is_empty() && target_block.is_none() {
                        target_block = scrape_target_block(host, &scrape, options.target_source);
                    }
                    evaluation.target_count += discovered.len();
                    targets.extend(discovered.into_iter().map(|target| target.target));
                }
            }
        }

        if collect_hosts {
            let reason = if let Some(filtered_reason) = filtered_reason {
                Some(filtered_reason.as_str())
            } else if !draft.enabled {
                Some(CoverageReason::DisabledAssignment.as_str())
            } else if targets.is_empty() {
                Some(
                    target_block
                        .map_or(CoverageReason::NoTarget, |block| block.reason())
                        .as_str(),
                )
            } else {
                None
            };
            evaluation.hosts.push(TargetRuleHostEvaluation {
                host_id: host.host_id,
                host_name: host.host_name.clone(),
                kind: host.kind.clone(),
                status: host.status.clone(),
                matched: true,
                scrape_eligible,
                reason,
                targets,
                explain,
            });
        }
    }

    tx.commit().await.map_err(AppError::DatabaseSource)?;
    Ok(evaluation)
}

/// Build the draft rule's effective assignment rows exactly as the saved-rule
/// resolution would: one row per profile item, carrying the rule predicate as
/// its source so the canonical effective-assignment predicate selects it.
fn draft_rule_assignments(
    draft: &TargetRuleDraft,
    profiles: &[ProfileWithItems],
) -> Vec<ProfileAssignment> {
    let mut assignments = Vec::new();
    for profile in profiles {
        for item in &profile.items {
            let mut assignment = profile_item_assignment(&profile.profile, item, None);
            assignment.enabled = draft.enabled;
            assignment.scope_type = "rule".to_string();
            assignment.scope_id = None;
            assignment.source = Some(Box::new(RuleSource {
                rule_id: Uuid::nil(),
                match_: draft.match_.clone(),
            }));
            assignments.push(assignment);
        }
    }
    assignments
}

/// Refuse a rule that matches no host visible to the acting caller.
///
/// Runs under the caller's own `Read × CONNECTION_TARGET` visibility and never
/// a machine service-discovery identity, so a caller cannot use this check as
/// an estate-wide existence oracle.
async fn ensure_target_rule_has_matches(
    state: &AppState,
    request_context: &RequestContext,
    draft: &TargetRuleDraft,
) -> Result<(), AppError> {
    let visibility = resolve_discovery_visibility(state, request_context).await?;
    let evaluation = evaluate_target_rule(state, draft, false, Some(&visibility), None).await?;
    if evaluation.matched_host_count == 0 {
        return Err(AppError::Validation(ZERO_MATCH_REFUSED.to_string()));
    }
    Ok(())
}

async fn ensure_target_rule_profiles_fit(
    state: &AppState,
    draft: &TargetRuleDraft,
) -> Result<(), AppError> {
    let mut tx = begin_monitoring_snapshot(state).await?;
    fetch_profiles_with_items(&mut tx, &draft.profile_ids)
        .await?
        .ok_or_else(|| AppError::Validation(UNKNOWN_PROFILE.to_string()))?;
    tx.commit().await.map_err(AppError::DatabaseSource)?;
    Ok(())
}

// ===========================================================================
// Response mapping
// ===========================================================================

fn target_rule_response(record: TargetRuleRecord) -> TargetRuleResponse {
    TargetRuleResponse {
        id: record.id,
        canonical_match: record.match_.to_json(),
        enabled: record.enabled,
        profile_ids: record
            .profiles
            .into_iter()
            .map(|profile| profile.profile_id)
            .collect(),
        created_at: record.created_at.to_rfc3339(),
        updated_at: record.updated_at.to_rfc3339(),
    }
}

fn preview_host_response(host: &TargetRuleHostEvaluation) -> TargetRulePreviewHost {
    TargetRulePreviewHost {
        host_id: host.host_id,
        host_name: host.host_name.clone(),
        kind: host.kind.clone(),
        status: host.status.clone(),
        matched: host.matched,
        scrape_eligible: host.scrape_eligible,
        reason: host.reason.map(str::to_string),
        target_count: host.targets.len(),
        targets: host.targets.clone(),
        explain: TargetRuleExplain {
            fields: host
                .explain
                .iter()
                .map(|field| TargetRuleExplainField {
                    field: field.field.to_string(),
                    matched_values: field.matched_values.clone(),
                })
                .collect(),
        },
    }
}

// ===========================================================================
// Handlers
// ===========================================================================

/// List monitoring target rules.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/target-rules",
    tag = "monitoring",
    params(TargetRuleListQuery),
    responses(
        (status = 200, description = "Target rules with their ordered profile sets", body = TargetRuleListResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn list_target_rules(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<TargetRuleListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    let (limit, offset) = normalize_page(query.limit, query.offset);
    match monitoring_persistence::list_target_rules(&state.db_pool).await {
        Ok(records) => {
            let total = records.len();
            let items = records
                .into_iter()
                .skip(offset as usize)
                .take(limit as usize)
                .map(target_rule_response)
                .collect();
            (
                StatusCode::OK,
                Json(TargetRuleListResponse {
                    items,
                    total,
                    limit,
                    offset,
                }),
            )
                .into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

/// Get one monitoring target rule.
#[utoipa::path(
    get,
    path = "/api/v1/monitoring/target-rules/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Monitoring target rule id")),
    responses(
        (status = 200, description = "Target rule with its ordered profile set", body = TargetRuleResponse),
        (status = 404, description = "Monitoring target rule not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn get_target_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    match monitoring_persistence::find_target_rule(&state.db_pool, id).await {
        Ok(Some(record)) => (StatusCode::OK, Json(target_rule_response(record))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound(TARGET_RULE_NOT_FOUND.to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a monitoring target rule.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/target-rules",
    tag = "monitoring",
    request_body = TargetRuleWriteRequest,
    responses(
        (status = 201, description = "Target rule created", body = TargetRuleResponse),
        (status = 400, description = "Validation error, including a rule that matches no visible host without `allow_empty`", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn create_target_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<TargetRuleWriteRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Create).await
    {
        return handle_app_error(error);
    }

    let draft =
        match TargetRuleDraft::from_parts(&payload.match_, payload.enabled, payload.profile_ids) {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    if let Err(error) = draft.validate_profile_set() {
        return handle_app_error(error);
    }
    if !payload.allow_empty {
        if let Err(error) = ensure_target_rule_has_matches(&state, &request_context, &draft).await {
            return handle_app_error(error);
        }
    }
    if let Err(error) = ensure_target_rule_profiles_fit(&state, &draft).await {
        return handle_app_error(error);
    }

    match monitoring_persistence::create_target_rule(
        &state.db_pool,
        &draft.match_,
        draft.enabled,
        &draft.profile_ids,
    )
    .await
    {
        Ok(record) => (StatusCode::CREATED, Json(target_rule_response(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Replace a monitoring target rule, its ordered profile set included.
#[utoipa::path(
    put,
    path = "/api/v1/monitoring/target-rules/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Monitoring target rule id")),
    request_body = TargetRuleWriteRequest,
    responses(
        (status = 200, description = "Target rule replaced", body = TargetRuleResponse),
        (status = 400, description = "Validation error, including a rule that matches no visible host without `allow_empty`", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Monitoring target rule not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn update_target_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<TargetRuleWriteRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Update).await
    {
        return handle_app_error(error);
    }

    // An unknown rule is a 404 like every other monitoring update, before the
    // draft-specific validation of this request.
    match monitoring_persistence::find_target_rule(&state.db_pool, id).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            return handle_app_error(AppError::NotFound(TARGET_RULE_NOT_FOUND.to_string()));
        }
        Err(error) => return handle_app_error(error),
    }

    let draft =
        match TargetRuleDraft::from_parts(&payload.match_, payload.enabled, payload.profile_ids) {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    if let Err(error) = draft.validate_profile_set() {
        return handle_app_error(error);
    }
    if !payload.allow_empty {
        if let Err(error) = ensure_target_rule_has_matches(&state, &request_context, &draft).await {
            return handle_app_error(error);
        }
    }
    if let Err(error) = ensure_target_rule_profiles_fit(&state, &draft).await {
        return handle_app_error(error);
    }

    match monitoring_persistence::replace_target_rule(
        &state.db_pool,
        id,
        &draft.match_,
        draft.enabled,
        &draft.profile_ids,
    )
    .await
    {
        Ok(record) => (StatusCode::OK, Json(target_rule_response(record))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a monitoring target rule; its profile associations cascade.
#[utoipa::path(
    delete,
    path = "/api/v1/monitoring/target-rules/{id}",
    tag = "monitoring",
    params(("id" = Uuid, Path, description = "Monitoring target rule id")),
    responses(
        (status = 204, description = "Target rule deleted"),
        (status = 404, description = "Monitoring target rule not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn delete_target_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) =
        ensure_monitoring_config_write(&state, &request_context, Action::Delete).await
    {
        return handle_app_error(error);
    }

    match monitoring_persistence::delete_target_rule(&state.db_pool, id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(AppError::NotFound(_)) => {
            handle_app_error(AppError::NotFound(TARGET_RULE_NOT_FOUND.to_string()))
        }
        Err(error) => handle_app_error(error),
    }
}

/// Preview a draft target rule: matched hosts, canonical per-field explain and
/// the targets the saved rule would emit.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/target-rules/preview",
    tag = "monitoring",
    params(TargetRulePreviewQuery),
    request_body = TargetRuleDraftRequest,
    responses(
        (status = 200, description = "Draft rule evaluation over the caller's visible inventory", body = TargetRulePreviewResponse),
        (status = 400, description = "Validation error, including a profile set that cannot be resolved", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "The requested host is not visible or does not exist", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    )
)]
pub async fn preview_target_rule(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Query(query): Query<TargetRulePreviewQuery>,
    EnvelopeJson(payload): EnvelopeJson<TargetRuleDraftRequest>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_monitoring_config_read(&state, &request_context).await {
        return handle_app_error(error);
    }

    let draft =
        match TargetRuleDraft::from_parts(&payload.match_, payload.enabled, payload.profile_ids) {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };
    if let Err(error) = draft.validate_profile_set() {
        return handle_app_error(error);
    }
    let visibility = match resolve_discovery_visibility(&state, &request_context).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    let evaluation =
        match evaluate_target_rule(&state, &draft, true, Some(&visibility), query.host_id).await {
            Ok(value) => value,
            Err(error) => return handle_app_error(error),
        };

    let (limit, offset) = normalize_page(query.limit, query.offset);
    let hosts_total = evaluation.hosts.len();
    let hosts = evaluation
        .hosts
        .iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(preview_host_response)
        .collect::<Vec<_>>();
    let has_more = (offset as usize).saturating_add(hosts.len()) < hosts_total;

    (
        StatusCode::OK,
        Json(TargetRulePreviewResponse {
            canonical_match: draft.match_.to_json(),
            matched_host_count: evaluation.matched_host_count,
            scrape_eligible_host_count: evaluation.scrape_eligible_host_count,
            target_count: evaluation.target_count,
            hosts,
            limit,
            offset,
            has_more,
            scan_limit: evaluation.scan_limit,
            target_budget: evaluation.target_budget,
        }),
    )
        .into_response()
}
