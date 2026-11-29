//! Exporter discovery report ingestion route.
//!
//! The discovery playbook reports one host's bounded evidence with its sandbox
//! job token. This handler authenticates that run-bound token, resolves the
//! contract report against the host's own monitoring configuration, probes the
//! allowed endpoints, and stores the report as a run artifact. The artifact, its
//! callback quotas and the source-owned projection commit in one transaction, so
//! neither can exist without the other. It never grants catalog, assignment or
//! source CRUD.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use crate::api::access_control_helpers::build_access_control_service;
use crate::api::connection_authz_attributes::{
    batch_connection_target_is_allowed, resolve_connection_target_facets,
};
use crate::api::connection_target_visibility::{
    ConnectionTargetVisibility, JobBoundHostRead, compile_job_bound_host_read,
    resolve_job_bound_host_read,
};
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::EnvelopeJson;
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use crate::contexts::playbooks::application::CreateArtifactInput;
use crate::contexts::playbooks::domain::{JobTokenAudience, PlaybookArtifact, PlaybookJobToken};
use crate::contexts::playbooks::infrastructure::persistence::SqlxPlaybookRepository;
use piping_inventory_domain::access_control::domain::principal::ServicePrincipalScope;
use piping_inventory_domain::access_control::domain::{Action, Principal, ResourceType};
use piping_inventory_domain::access_control::application::lock_policy_inputs_on_connection;
use piping_inventory_domain::access_control::infrastructure::persistence::repositories::service_principal_repository::load_service_principal_on_connection;
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::inventory::application::connection_target_authorization::resolve_locked_typed_connection_target_authorization_facets;
use piping_inventory_domain::inventory::domain::DiscoveryHostFilters;
use piping_inventory_domain::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use piping_inventory_domain::shared::request_context::{PlaybookJobBinding, RequestContext};
use piping_monitoring::application::exporter_discovery::{
    CollectionOptions, DiscoveryCollectionArtifact, ExtraEndpoint,
};
use piping_monitoring::application::exporter_discovery_ingest::{
    DiscoveryIngestInput, DiscoveryProbeAdmission, ingest_discovery_run,
};
use piping_monitoring::application::exporter_discovery_reconcile::{
    AbsenceMode, DiscoveryPolicy, ReconcileInput, ReconcileOutcome, reconcile_report_in_tx,
};
use piping_monitoring::application::exporter_probe::ProbeSettings;
use piping_monitoring::application::read_model::{
    enrich_hosts_with_monitoring, fetch_discovery_hosts,
};
use piping_monitoring::domain::exporter_discovery::{
    DISCOVERY_REPORT_ARTIFACT_TYPE, DiscoveryReport,
};
use piping_monitoring::infrastructure::discovery_store::{HostScope, begin_source_tx};

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DiscoveryReportResponse {
    pub report: DiscoveryReport,
    pub artifact_id: Uuid,
    pub probe_target_count: usize,
    pub reconcile: ReconcileOutcome,
}

/// Ingest one host's exporter discovery evidence.
#[utoipa::path(
    post,
    path = "/api/v1/monitoring/discovery/report",
    tag = "monitoring",
    request_body = DiscoveryCollectionArtifact,
    responses(
        (status = 201, description = "Discovery report stored", body = DiscoveryReportResponse),
        (status = "4XX", description = "Discovery report rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Discovery report ingestion failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn ingest_discovery_report(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    EnvelopeJson(collection): EnvelopeJson<DiscoveryCollectionArtifact>,
) -> Response {
    let raw_token = match bearer_token(&headers) {
        Ok(token) => token,
        Err(error) => return handle_app_error(error),
    };
    let token = match state
        .services
        .playbooks
        .validate_artifact_job_token(raw_token.as_str(), Utc::now())
        .await
    {
        Ok(token) => token,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = ensure_run_binding(&token, &collection) {
        return handle_app_error(error);
    }
    let run = match state.services.playbooks.get_run(token.run_id).await {
        Ok(Some(run)) => run,
        Ok(None) => return handle_app_error(AppError::Forbidden("discovery run not found".into())),
        Err(error) => return handle_app_error(error),
    };
    if run.run_group_id != collection.run_group_id {
        return handle_app_error(AppError::Forbidden(
            "discovery report group does not match the job token".to_string(),
        ));
    }
    let admission =
        match authorize_reconciliation(&state, &request_id, &headers, &token, &collection).await {
            Ok(admission) => admission,
            Err(error) => return handle_app_error(error),
        };

    let filters = DiscoveryHostFilters {
        host_id: Some(collection.host_id),
        fetch_limit: 1,
        ..DiscoveryHostFilters::host_only()
    };
    let hosts = match fetch_discovery_hosts(&state.repositories.discovery, &filters, None).await {
        Ok(hosts) => hosts,
        Err(error) => return handle_app_error(error),
    };
    let mut hosts =
        match enrich_hosts_with_monitoring(&state.db_pool, &state.settings.monitoring, hosts).await
        {
            Ok(hosts) => hosts,
            Err(error) => return handle_app_error(error),
        };
    let Some(host) = hosts.pop() else {
        return handle_app_error(AppError::NotFound(
            "Discovery host was not found".to_string(),
        ));
    };
    if host.kind != collection.source_kind {
        return handle_app_error(AppError::Validation(
            "discovery collection source kind does not match the host".to_string(),
        ));
    }

    let probe_settings = match ProbeSettings::validated(collection.options.probe_timeout_ms) {
        Ok(settings) => settings,
        Err(error) => return handle_app_error(error),
    };
    let policy = match DiscoveryPolicy::validated(
        &collection.options.absence_policy,
        collection.options.absence_confirm_runs,
        collection.options.restore_on_reappearance,
    ) {
        Ok(policy) => policy,
        Err(error) => return handle_app_error(error),
    };
    let host_name = host.host_name.clone();
    let source_kind = host.kind.clone();
    let host_scope = HostScope {
        site_id: host.site_id,
        tenant_id: host.tenant_id,
        role_id: host.role_id,
        kind: host.kind.clone(),
    };
    let result = match ingest_discovery_run(
        DiscoveryIngestInput {
            collection: collection.clone(),
            host,
            admission,
        },
        probe_settings,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => return handle_app_error(error),
    };
    let report_json = match serde_json::to_value(&result.report) {
        Ok(value) => value,
        Err(error) => {
            return handle_app_error(AppError::Internal(format!(
                "discovery report serialization failed: {error}"
            )));
        }
    };
    let (artifact, reconcile) = match commit_discovery_report(
        &state,
        &request_id,
        &headers,
        &token,
        DiscoveryCommit {
            raw_token: raw_token.as_str(),
            collection: &collection,
            report: &result.report,
            report_json,
            host_name: &host_name,
            source_kind: &source_kind,
            host_scope,
            policy,
        },
    )
    .await
    {
        Ok(committed) => committed,
        Err(error) => return handle_app_error(error),
    };

    (
        StatusCode::CREATED,
        Json(DiscoveryReportResponse {
            report: result.report,
            artifact_id: artifact.id,
            probe_target_count: result.probe_target_count,
            reconcile,
        }),
    )
        .into_response()
}

struct DiscoveryCommit<'a> {
    raw_token: &'a str,
    collection: &'a DiscoveryCollectionArtifact,
    report: &'a DiscoveryReport,
    report_json: serde_json::Value,
    host_name: &'a str,
    source_kind: &'a str,
    host_scope: HostScope,
    policy: DiscoveryPolicy,
}

/// Commit the artifact, quota and projection under the source and run locks.
async fn commit_discovery_report(
    state: &AppState,
    request_id: &RequestId,
    headers: &HeaderMap,
    token: &PlaybookJobToken,
    commit: DiscoveryCommit<'_>,
) -> Result<(PlaybookArtifact, ReconcileOutcome), AppError> {
    let mut tx = begin_source_tx(&state.db_pool, commit.collection.host_id).await?;
    let (artifact, group_id) = state
        .services
        .playbooks
        .create_artifact_in_tx(
            &mut tx,
            commit.collection.run_id,
            commit.raw_token,
            CreateArtifactInput {
                artifact_type: DISCOVERY_REPORT_ARTIFACT_TYPE.to_string(),
                name: format!("exporter-discovery-report-{}", commit.collection.host_id),
                content_type: Some("application/json".to_string()),
                content_json: Some(commit.report_json),
                content_text: None,
            },
            JobTokenAudience::Sandbox,
            Utc::now(),
        )
        .await?;
    if group_id != commit.collection.run_group_id {
        return Err(AppError::Forbidden("Discovery run group changed".into()));
    }
    let context = discovery_request_context(request_id, headers, token);
    authorize_locked_reconciliation(
        &mut tx,
        state,
        &context,
        group_id,
        commit.collection,
        &commit.host_scope,
    )
    .await?;
    // The history read includes this report, even though it has not committed.
    let reconcile = reconcile_report_in_tx(
        &mut tx,
        &ReconcileInput {
            host_id: commit.collection.host_id,
            host_name: commit.host_name,
            source_kind: commit.source_kind,
            host_scope: commit.host_scope,
            policy: commit.policy,
            report: commit.report,
        },
    )
    .await?;
    tx.commit().await.map_err(classify_sqlx_error_owned)?;
    Ok((artifact, reconcile))
}

fn discovery_request_context(
    request_id: &RequestId,
    headers: &HeaderMap,
    token: &PlaybookJobToken,
) -> RequestContext {
    let mut context = build_request_context(request_id, None, headers);
    context.playbook_job_binding = Some(PlaybookJobBinding {
        token_id: token.id,
        run_id: token.run_id,
        target_kind: token.target_kind.clone(),
        target_id: token.target_id,
    });
    context
}

fn discovery_host_kind(collection: &DiscoveryCollectionArtifact) -> Result<EndpointType, AppError> {
    match collection.source_kind.as_str() {
        "device" => Ok(EndpointType::Device),
        "virtual_machine" => Ok(EndpointType::VirtualMachine),
        _ => Err(AppError::Forbidden("invalid discovery host kind".into())),
    }
}

fn ensure_monitoring_write(
    state: &AppState,
    bound: &JobBoundHostRead,
    context: &RequestContext,
) -> Result<(), AppError> {
    let service = build_access_control_service(state);
    for action in [Action::Create, Action::Update] {
        if !bound.permits(&service, context, action, ResourceType::Monitoring)? {
            return Err(AppError::Forbidden("Access denied".into()));
        }
    }
    Ok(())
}

async fn authorize_reconciliation(
    state: &AppState,
    request_id: &RequestId,
    headers: &HeaderMap,
    token: &PlaybookJobToken,
    collection: &DiscoveryCollectionArtifact,
) -> Result<DiscoveryProbeAdmission, AppError> {
    let context = discovery_request_context(request_id, headers, token);
    let kind = discovery_host_kind(collection)?;
    let bound = resolve_job_bound_host_read(state, &context, kind, collection.host_id).await?;
    match &bound.visibility {
        ConnectionTargetVisibility::All => {}
        ConnectionTargetVisibility::None => {
            return Err(AppError::Forbidden("Access denied".into()));
        }
        ConnectionTargetVisibility::Restricted(predicate) => {
            let facets = resolve_connection_target_facets(state, token.target_id)
                .await?
                .ok_or_else(|| AppError::Forbidden("discovery target unavailable".into()))?;
            if !batch_connection_target_is_allowed(predicate, token.target_id, Some(&facets)) {
                return Err(AppError::Forbidden("Access denied".into()));
            }
        }
    }
    let group =
        SqlxPlaybookRepository::get_run_group_on_executor(&state.db_pool, collection.run_group_id)
            .await?
            .ok_or_else(|| AppError::Forbidden("discovery run group unavailable".into()))?;
    ensure_monitoring_write(state, &bound, &context)?;
    validate_launch_authority(&group.launch_spec.options.extra_vars, collection)
}

async fn authorize_locked_reconciliation(
    tx: &mut Transaction<'_, Postgres>,
    state: &AppState,
    request: &RequestContext,
    group_id: Uuid,
    collection: &DiscoveryCollectionArtifact,
    observed: &HostScope,
) -> Result<(), AppError> {
    let group = SqlxPlaybookRepository::get_run_group_on_executor(&mut **tx, group_id)
        .await?
        .ok_or_else(|| AppError::Forbidden("Discovery run group unavailable".into()))?;
    validate_launch_authority(&group.launch_spec.options.extra_vars, collection)?;
    // The sandbox callback has locked the validated run, group and owner rows.
    let actor = match (group.requested_by_user_id, group.service_principal_id) {
        (Some(id), None) => Principal::user(id),
        (None, Some(id)) => {
            load_service_principal_on_connection(&mut **tx, id, ServicePrincipalScope::Playbook)
                .await?
        }
        _ => {
            return Err(AppError::Forbidden(
                "Discovery requires exactly one principal".into(),
            ));
        }
    };
    let host_id = collection.host_id;
    let endpoint = DataflowEndpoint {
        object_type: discovery_host_kind(collection)?,
        object_id: host_id,
    };
    let candidates =
        [EndpointType::Device, EndpointType::VirtualMachine].map(|object_type| DataflowEndpoint {
            object_type,
            object_id: host_id,
        });
    // The pre-transaction admission check has already refused an unauthorized
    // caller, so only an admitted request reaches this wait. Share-lock the exact
    // typed row and its site before reading the facets: the same lock also keeps
    // the observed-scope comparison and the policy evaluation below true until
    // this transaction commits.
    let facets = resolve_locked_typed_connection_target_authorization_facets(
        tx,
        &candidates.into_iter().collect(),
    )
    .await?;
    let current = facets
        .get(&endpoint)
        .filter(|_| facets.len() == 1)
        .ok_or_else(|| AppError::Forbidden("Discovery target unavailable or ambiguous".into()))?;
    if observed.site_id != current.site_id
        || observed.tenant_id != current.tenant_id
        || observed.role_id != current.role_id
    {
        return Err(AppError::Conflict("Discovery target scope changed".into()));
    }
    let access = build_access_control_service(state);
    lock_policy_inputs_on_connection(&mut **tx).await?;
    let policies = access
        .resolve_policies_for_principal_on_connection(&mut **tx, &actor)
        .await?;
    let bound = compile_job_bound_host_read(&access, request, actor, policies)?;
    match &bound.visibility {
        ConnectionTargetVisibility::All => {}
        ConnectionTargetVisibility::Restricted(predicate)
            if batch_connection_target_is_allowed(predicate, host_id, Some(current)) => {}
        _ => return Err(AppError::Forbidden("Access denied".into())),
    }
    ensure_monitoring_write(state, &bound, request)
}

#[derive(Deserialize)]
struct DiscoveryLaunchAuthority {
    piping_discovery_host_inspection: bool,
    piping_discovery_endpoint_probe: bool,
    piping_discovery_detect_exporter_type: bool,
    piping_discovery_labels: std::collections::BTreeMap<String, String>,
    piping_discovery_excluded_hosts: Vec<String>,
    piping_discovery_excluded_ports: Vec<u16>,
    piping_discovery_extra_endpoints: Vec<ExtraEndpoint>,
    piping_discovery_probe_timeout_ms: u64,
    piping_discovery_probe_concurrency: usize,
    piping_discovery_max_endpoints_per_host: usize,
    piping_discovery_absence_policy: String,
    piping_discovery_absence_confirm_runs: u32,
    piping_discovery_restore_on_reappearance: bool,
}

fn validate_launch_authority(
    extra_vars: &serde_json::Value,
    collection: &DiscoveryCollectionArtifact,
) -> Result<DiscoveryProbeAdmission, AppError> {
    let authority: DiscoveryLaunchAuthority =
        serde_json::from_value(extra_vars.clone()).map_err(|_| {
            AppError::Forbidden("discovery launch authority is missing or invalid".into())
        })?;
    let saved = CollectionOptions {
        detect_exporter_type: authority.piping_discovery_detect_exporter_type,
        labels: authority.piping_discovery_labels.clone(),
        excluded_hosts: authority.piping_discovery_excluded_hosts.clone(),
        excluded_ports: authority.piping_discovery_excluded_ports.clone(),
        extra_endpoints: authority.piping_discovery_extra_endpoints.clone(),
        probe_timeout_ms: authority.piping_discovery_probe_timeout_ms,
        probe_concurrency: authority.piping_discovery_probe_concurrency,
        max_endpoints_per_host: authority.piping_discovery_max_endpoints_per_host,
        absence_policy: authority.piping_discovery_absence_policy.clone(),
        absence_confirm_runs: authority.piping_discovery_absence_confirm_runs,
        restore_on_reappearance: authority.piping_discovery_restore_on_reappearance,
    };
    saved.validate(collection.host_id).map_err(|_| {
        AppError::Forbidden("discovery launch authority is missing or invalid".into())
    })?;
    let options = &collection.options;
    let saved_policy = DiscoveryPolicy::validated(
        &saved.absence_policy,
        saved.absence_confirm_runs,
        saved.restore_on_reappearance,
    )?;
    let requested_policy = DiscoveryPolicy::validated(
        &options.absence_policy,
        options.absence_confirm_runs,
        options.restore_on_reappearance,
    )?;
    let expanded = (collection.sources.host_inspection
        && !authority.piping_discovery_host_inspection)
        || (collection.sources.endpoint_probe && !authority.piping_discovery_endpoint_probe)
        || (options.detect_exporter_type && !saved.detect_exporter_type)
        || options
            .labels
            .iter()
            .any(|(key, value)| saved.labels.get(key) != Some(value))
        || authority
            .piping_discovery_excluded_hosts
            .iter()
            .any(|host| !options.excluded_hosts.contains(host))
        || authority
            .piping_discovery_excluded_ports
            .iter()
            .any(|port| !options.excluded_ports.contains(port))
        || options.probe_timeout_ms > authority.piping_discovery_probe_timeout_ms
        || options.probe_concurrency > authority.piping_discovery_probe_concurrency
        || options.max_endpoints_per_host > authority.piping_discovery_max_endpoints_per_host
        || (requested_policy.mode == AbsenceMode::Automatic
            && (saved_policy.mode != AbsenceMode::Automatic
                || requested_policy.confirm_runs < saved_policy.confirm_runs
                || (requested_policy.restore_on_reappearance
                    && !saved_policy.restore_on_reappearance)));
    if expanded {
        return Err(AppError::Forbidden(
            "discovery report exceeds saved launch authority".into(),
        ));
    }
    Ok(DiscoveryProbeAdmission {
        approved_extra_endpoints: authority.piping_discovery_extra_endpoints,
    })
}

pub(crate) fn ensure_run_binding(
    token: &crate::contexts::playbooks::domain::PlaybookJobToken,
    collection: &DiscoveryCollectionArtifact,
) -> Result<(), AppError> {
    if token.run_id != collection.run_id {
        return Err(AppError::Forbidden(
            "discovery report run does not match the job token".to_string(),
        ));
    }
    if token.target_kind != "connection_target"
        || token.target_id != collection.connection_target_id
    {
        return Err(AppError::Forbidden(
            "discovery report target does not match the job token".to_string(),
        ));
    }
    if token.source_kind != collection.source_kind || token.source_id != collection.host_id {
        return Err(AppError::Forbidden(
            "discovery report source does not match the job token".to_string(),
        ));
    }
    Ok(())
}

fn bearer_token(headers: &HeaderMap) -> Result<String, AppError> {
    let value = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| AppError::Auth("TOKEN_MISSING".to_string()))?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| AppError::Auth("TOKEN_INVALID".to_string()))?;
    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contexts::playbooks::domain::{
        JobTokenAudience, PlaybookJobToken, PlaybookJobTokenStatus,
    };
    use serde_json::json;

    fn token() -> PlaybookJobToken {
        PlaybookJobToken {
            id: Uuid::from_u128(1),
            run_id: Uuid::from_u128(2),
            target_kind: "connection_target".to_string(),
            target_id: Uuid::from_u128(3),
            source_kind: "virtual_machine".to_string(),
            source_id: Uuid::from_u128(4),
            token_prefix: "pjt".to_string(),
            status: PlaybookJobTokenStatus::Active,
            scopes: json!(["artifact:create"]),
            audience: JobTokenAudience::Sandbox,
            owner_user_id: None,
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            last_used_at: None,
            revoked_at: None,
            metadata: json!({}),
        }
    }

    fn collection() -> DiscoveryCollectionArtifact {
        serde_json::from_value(json!({
            "schema_version": 1,
            "run_id": Uuid::from_u128(2),
            "run_group_id": Uuid::from_u128(5),
            "connection_target_id": Uuid::from_u128(3),
            "host_id": Uuid::from_u128(4),
            "host_name": "db-01",
            "source_kind": "virtual_machine",
            "platform": "linux",
            "started_at": "2026-11-10T00:00:00Z",
            "finished_at": "2026-11-10T00:00:05Z",
            "sources": {"host_inspection": true, "endpoint_probe": true},
            "coverage": {
                "listeners": "complete",
                "services": "complete",
                "processes": "complete",
                "containers": "not_installed",
                "listener_owners": "complete"
            },
            "raw": {}
        }))
        .unwrap()
    }

    fn authority() -> serde_json::Value {
        json!({
            "piping_discovery_host_inspection": true,
            "piping_discovery_endpoint_probe": true,
            "piping_discovery_detect_exporter_type": true,
            "piping_discovery_labels": {},
            "piping_discovery_excluded_hosts": ["excluded"],
            "piping_discovery_excluded_ports": [22],
            "piping_discovery_extra_endpoints": [{"host":"10.0.0.1","port":9100}],
            "piping_discovery_probe_timeout_ms": 3000,
            "piping_discovery_probe_concurrency": 4,
            "piping_discovery_max_endpoints_per_host": 64,
            "piping_discovery_absence_policy": "manual",
            "piping_discovery_absence_confirm_runs": 3,
            "piping_discovery_restore_on_reappearance": true
        })
    }

    #[test]
    fn callback_cannot_change_saved_typing_or_labels() {
        let mut saved = authority();
        saved["piping_discovery_detect_exporter_type"] = json!(false);
        saved["piping_discovery_labels"] = json!({"team": "metrics"});
        let mut report = collection();
        report.options.excluded_hosts.push("excluded".into());
        report.options.excluded_ports.push(22);
        report.options.detect_exporter_type = false;
        report
            .options
            .labels
            .insert("team".into(), "metrics".into());
        assert!(validate_launch_authority(&saved, &report).is_ok());
        report.options.detect_exporter_type = true;
        assert!(validate_launch_authority(&saved, &report).is_err());
        report.options.detect_exporter_type = false;
        report
            .options
            .labels
            .insert("leak".into(), "synthetic-argv-secret".into());
        assert!(validate_launch_authority(&saved, &report).is_err());
        report.options.labels.clear();
        assert!(validate_launch_authority(&saved, &report).is_ok());
        report
            .options
            .labels
            .insert("team".into(), "changed".into());
        assert!(validate_launch_authority(&saved, &report).is_err());
        saved["piping_discovery_labels"] = json!({"": "invalid"});
        assert!(validate_launch_authority(&saved, &report).is_err());
        saved
            .as_object_mut()
            .unwrap()
            .remove("piping_discovery_labels");
        assert!(validate_launch_authority(&saved, &report).is_err());
    }

    #[test]
    fn callback_cannot_expand_saved_network_authority() {
        let authority = authority();
        let mut report = collection();
        report.options.excluded_hosts.push("excluded".into());
        report.options.excluded_ports.push(22);
        assert!(validate_launch_authority(&authority, &report).is_ok());
        assert!(validate_launch_authority(&json!({}), &report).is_err());
        let mut disabled = authority.clone();
        disabled["piping_discovery_endpoint_probe"] = json!(false);
        assert!(validate_launch_authority(&disabled, &report).is_err());
        let mut altered = report.clone();
        altered.options.excluded_ports.clear();
        assert!(validate_launch_authority(&authority, &altered).is_err());
        altered = report.clone();
        altered.options.probe_timeout_ms += 1;
        assert!(validate_launch_authority(&authority, &altered).is_err());
        altered = report.clone();
        altered.options.extra_endpoints.push(
            serde_json::from_value(json!({
                "host":"10.0.0.1", "port":9101
            }))
            .unwrap(),
        );
        let admitted = validate_launch_authority(&authority, &altered).unwrap();
        assert!(
            !admitted
                .approved_extra_endpoints
                .contains(&altered.options.extra_endpoints[0])
        );
        altered = report.clone();
        altered.options.absence_policy = " AUTOMATIC ".into();
        assert!(validate_launch_authority(&authority, &altered).is_err());
    }

    #[test]
    fn invalid_saved_authority_is_rejected_even_when_callback_omits_its_extra() {
        let mut report = collection();
        report.options.excluded_hosts.push("excluded".into());
        report.options.excluded_ports.push(22);
        assert!(report.options.extra_endpoints.is_empty());
        assert!(validate_launch_authority(&authority(), &report).is_ok());
        for (field, value) in [
            (
                "piping_discovery_extra_endpoints",
                json!([{
                    "host":"127.0.0.1", "port":9100, "path":"/metrics#fragment"
                }]),
            ),
            ("piping_discovery_probe_timeout_ms", json!(30_001)),
            ("piping_discovery_probe_concurrency", json!(17)),
            ("piping_discovery_max_endpoints_per_host", json!(1_000_000)),
            ("piping_discovery_absence_policy", json!("invalid")),
            ("piping_discovery_absence_confirm_runs", json!(0)),
            ("piping_discovery_absence_confirm_runs", json!(51)),
        ] {
            let mut invalid = authority();
            invalid[field] = value;
            assert!(
                matches!(
                    validate_launch_authority(&invalid, &report),
                    Err(AppError::Forbidden(_))
                ),
                "accepted invalid saved {field}"
            );
        }
    }

    #[test]
    fn discovery_launch_rejects_fragment_and_query_paths_before_dispatch() {
        use crate::contexts::playbooks::domain::parameters::{
            compile_vars_schema, resolve_parameters,
        };
        let schema: serde_json::Value = serde_json::from_slice(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../ansible/playbooks/system/exporter-discovery.vars-schema.json"
        )))
        .unwrap();
        let schema = compile_vars_schema(&schema).unwrap();
        for overrides in [
            json!({"unknown_discovery_option": true}),
            json!({"piping_discovery_detect_exporter_type": "true"}),
            json!({"piping_discovery_labels": {"team": 1}}),
        ] {
            assert!(
                resolve_parameters(Some(&schema), &json!({}), &overrides, &Default::default())
                    .is_err()
            );
        }
        for path in [
            "/metrics",
            "/metrics#fragment",
            "/metrics?token=x",
            "/met rics",
        ] {
            let overrides = json!({
                "piping_discovery_extra_endpoints": [{
                    "host": "127.0.0.1", "port": 9100, "path": path
                }]
            });
            let result =
                resolve_parameters(Some(&schema), &json!({}), &overrides, &Default::default());
            assert_eq!(result.is_ok(), path == "/metrics", "path: {path}");
        }
    }

    #[test]
    fn run_binding_accepts_only_the_same_run_target_and_source() {
        let token = token();
        assert!(ensure_run_binding(&token, &collection()).is_ok());

        let mut wrong_run = collection();
        wrong_run.run_id = Uuid::from_u128(99);
        assert!(ensure_run_binding(&token, &wrong_run).is_err());

        let mut wrong_target = collection();
        wrong_target.connection_target_id = Uuid::from_u128(99);
        assert!(ensure_run_binding(&token, &wrong_target).is_err());

        let mut wrong_source = collection();
        wrong_source.host_id = Uuid::from_u128(99);
        assert!(ensure_run_binding(&token, &wrong_source).is_err());

        let mut wrong_kind = collection();
        wrong_kind.source_kind = "device".to_string();
        assert!(ensure_run_binding(&token, &wrong_kind).is_err());
    }
}
