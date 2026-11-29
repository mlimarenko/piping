use std::collections::HashMap;

use crate::api::access_control_helpers::build_access_control_service;
use crate::api::connection_target_visibility::resolve_connection_target_visibility;
use crate::api::permission_helpers::ensure_inventory_collection_access;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{
    Action, ResourceType, VisibilityPredicate, compile_typed_inventory_visibility,
};
use piping_inventory_domain::custom_fields::domain::CustomFieldDefinition;
use piping_inventory_domain::inventory::domain::search::{
    InventorySearchAccess, InventorySearchResponse, SearchObjectType, ValidatedInventorySearch,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::search_repository;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::search_subjects::{
    self, SearchAccessMode, SubjectProjection,
};
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;

pub(crate) async fn search_access(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<InventorySearchAccess, AppError> {
    if request_context.user_id.is_none() {
        return Err(AppError::Auth("Authentication required".to_owned()));
    }
    // This endpoint authorizes rows through the compiled predicates below, not
    // an unfiltered collection read. A collection gate would reject callers
    // whose grants correctly cover only the rows they may search.
    resolve_search_access(state, request_context, true).await
}

pub(crate) async fn resolve_search_access(
    state: &AppState,
    request_context: &RequestContext,
    require_inventory: bool,
) -> Result<InventorySearchAccess, AppError> {
    resolve_access(state, request_context, require_inventory, require_inventory).await
}

/// Compile the caller's inventory access for one request.
///
/// `strict` keeps the pre-registry failure mode for tokens that had one;
/// `evaluate_gate` decides whether the collection-gated records can be read.
async fn resolve_access(
    state: &AppState,
    request_context: &RequestContext,
    strict: bool,
    evaluate_gate: bool,
) -> Result<InventorySearchAccess, AppError> {
    let service = build_access_control_service(state);
    let policies = service
        .resolve_policies_for_request(request_context)
        .await?;
    let context =
        service.constraint_context_for_request(request_context, ResourceType::Inventory, None)?;
    let token_patterns = if matches!(
        request_context.auth_method.as_str(),
        "api_token" | "playbook_job_token"
    ) {
        Some(
            request_context
                .api_token_scopes
                .iter()
                .filter(|scope| {
                    scope.action == Action::Read.as_str()
                        && scope.resource_type == ResourceType::Inventory.as_str()
                })
                .map(|scope| scope.resource_pattern.clone())
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let mut inventory = HashMap::new();
    for subject in search_subjects::subjects() {
        if search_subjects::access_mode(subject.token) == SearchAccessMode::InventoryCollectionRead
        {
            // Filled once below by the record's own collection gate.
            continue;
        }
        let predicate = compile_typed_inventory_visibility(
            &policies,
            &context,
            token_patterns.as_deref(),
            subject.token,
            subject.facets,
        );
        let predicate = match predicate {
            Ok(predicate) => predicate,
            Err(_) if !strict => VisibilityPredicate::Never,
            // A record added by this registry has no earlier failure mode: an
            // unevaluable scoped policy denies its rows instead of failing the
            // caller's whole search.
            Err(_) if !search_subjects::STRICT_VISIBILITY_TOKENS.contains(&subject.token) => {
                VisibilityPredicate::Never
            }
            Err(error) => return Err(AppError::Validation(error.to_string())),
        };
        inventory.insert(subject.token.to_owned(), predicate);
    }
    // The two admin-model records authorize one Inventory collection read and
    // have no row predicate. Evaluate that same gate once per request: a denial
    // contributes no rows or counts, while a database/internal failure propagates
    // unchanged so it cannot be mistaken for an empty result.
    let collection = if evaluate_gate {
        match ensure_inventory_collection_access(state, request_context, Action::Read).await {
            Ok(()) => VisibilityPredicate::Always,
            Err(AppError::Forbidden(_)) => VisibilityPredicate::Never,
            Err(error) => return Err(error),
        }
    } else {
        VisibilityPredicate::Never
    };
    for subject in search_subjects::subjects() {
        if search_subjects::access_mode(subject.token) == SearchAccessMode::InventoryCollectionRead
        {
            inventory.insert(subject.token.to_owned(), collection.clone());
        }
    }
    let connection_targets = resolve_connection_target_visibility(state, request_context)
        .await?
        .into_filter()
        .unwrap_or(VisibilityPredicate::Always);
    Ok(InventorySearchAccess {
        inventory,
        connection_targets,
    })
}

/// One request's compiled inventory search access.
///
/// Availability and execution share this value: the provider compiles it once
/// and reuses it for the query, so one request never resolves the caller's
/// policies twice.
pub(crate) struct InventorySearchScope {
    access: InventorySearchAccess,
}

impl InventorySearchScope {
    /// Whether at least one searchable record is readable for this caller.
    ///
    /// A row-scoped inventory grant qualifies. An empty or denied inventory
    /// scope does not, so the category is omitted instead of being reported as
    /// an authorized empty group. This deliberately does not test coarse
    /// collection permission, which would reject row-scoped grants.
    pub(crate) fn available(&self) -> bool {
        self.access
            .inventory
            .values()
            .any(|predicate| !matches!(predicate, VisibilityPredicate::Never))
    }

    pub(crate) fn access(&self) -> &InventorySearchAccess {
        &self.access
    }
}

/// Compile the provider's inventory scope once per request.
///
/// Compilation failures fold to per-record denial (`strict = false`) so a policy
/// the registry cannot express never rejects the caller's whole portal search;
/// the collection-gated records still evaluate their own gate.
pub(crate) async fn resolve_search_scope(
    state: &AppState,
    request_context: &RequestContext,
) -> Result<InventorySearchScope, AppError> {
    Ok(InventorySearchScope {
        access: resolve_access(state, request_context, false, true).await?,
    })
}

pub(crate) async fn search_definitions(
    state: &AppState,
    types: &[SearchObjectType],
) -> Result<HashMap<String, Vec<CustomFieldDefinition>>, AppError> {
    let tokens = types
        .iter()
        .map(|kind| kind.token())
        .collect::<Vec<&'static str>>();
    search_definitions_for_tokens(state, &tokens).await
}

/// Custom-field definitions for the requested subject tokens.
///
/// Two reads per request regardless of the number of subjects: the seeded
/// content-type rows and the definitions scoped to their ids. Expanding search
/// from six to every record must not add a definition query per token.
pub(crate) async fn search_definitions_for_tokens(
    state: &AppState,
    tokens: &[&str],
) -> Result<HashMap<String, Vec<CustomFieldDefinition>>, AppError> {
    let subjects = search_subjects::selected(tokens);
    let mut by_token = HashMap::new();
    if subjects.is_empty() {
        return Ok(by_token);
    }
    let content_types = state
        .services
        .custom_field_definitions
        .list_content_types(None, &[], &[])
        .await?;
    let mut id_of = HashMap::new();
    for row in &content_types {
        id_of.insert(format!("{}.{}", row.app_label, row.model), row.id);
    }
    let mut ids = Vec::new();
    for subject in &subjects {
        if let Some(id) = id_of.get(subject.token).copied() {
            ids.push(id);
        }
    }
    // A host projection also carries its site's custom fields.
    if subjects
        .iter()
        .any(|subject| matches!(subject.projection, SubjectProjection::Host { .. }))
    {
        if let Some(id) = id_of.get("dcim.site").copied() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(by_token);
    }
    let definitions = state
        .services
        .custom_field_definitions
        .list_for_content_types(&ids)
        .await?;
    for subject in &subjects {
        let Some(id) = id_of.get(subject.token).copied() else {
            by_token.insert(subject.token.to_owned(), Vec::new());
            continue;
        };
        by_token.insert(
            subject.token.to_owned(),
            definitions
                .iter()
                .filter(|definition| definition.object_types.contains(&id))
                .cloned()
                .collect(),
        );
    }
    if subjects
        .iter()
        .any(|subject| matches!(subject.projection, SubjectProjection::Host { .. }))
    {
        if let Some(id) = id_of.get("dcim.site").copied() {
            by_token.insert(
                "dcim.site".to_owned(),
                definitions
                    .iter()
                    .filter(|definition| definition.object_types.contains(&id))
                    .cloned()
                    .collect(),
            );
        }
    }
    Ok(by_token)
}

/// Runs the inventory search dataset for an already validated request.
///
/// This is the single inventory search execution entry: the portal search
/// inventory adapter and any future in-process consumer use it, while the public
/// `/api/v1/inventory/search` route no longer exists. Connections keeps using
/// [`resolve_search_access`] and [`search_definitions`] directly for its own
/// dataset.
pub(crate) async fn execute(
    state: &AppState,
    scope: &InventorySearchScope,
    request: &ValidatedInventorySearch,
) -> Result<InventorySearchResponse, AppError> {
    let tokens = request
        .types
        .iter()
        .map(String::as_str)
        .collect::<Vec<&str>>();
    if !tokens.is_empty() && search_subjects::selected(&tokens).len() != tokens.len() {
        return Err(AppError::Validation("Invalid inventory search".into()));
    }
    let access = scope.access();
    let definitions = search_definitions_for_tokens(state, &tokens).await?;
    search_repository::search(&state.db_pool, access, request, &definitions).await
}
