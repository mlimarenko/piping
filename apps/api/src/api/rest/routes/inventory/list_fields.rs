use axum::{Extension, Json, extract::State, http::HeaderMap, response::IntoResponse};
use serde::{Deserialize, Serialize};

use crate::api::connection_target_visibility::{
    resolve_connection_target_visibility, resolve_host_custom_field_visibility,
    resolve_inventory_connection_target_visibility,
};
use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::envelope_extractors::Query;
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType, VisibilityPredicate};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldDefinition, FilterLogic, UiVisible,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::search::{
    InventoryFieldOrigin, InventorySearchAccess, SearchFilterOperator, SearchObjectType,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::{
    dcim::{
        device_repository::DEVICE_COLUMNS,
        device_role_repository::DEVICE_ROLE_COLUMNS,
        device_type_repository::DEVICE_TYPE_COLUMNS,
        site_repository::{SITE_COLUMNS, SITE_TYPE_COLUMNS},
    },
    native::connection_target_repository::{CONNECTION_TARGET_COLUMNS, ConnectionTargetKindFilter},
    search_repository,
    virtualization::virtual_machine_repository::VIRTUAL_MACHINE_COLUMNS,
};
use piping_inventory_domain::shared::list_query::{
    ListColumn, ListOrdering, ListValueType, OrderingDirection, OrderingKey,
    custom_field_scalar_type, parse_ordering, resolve_list_ordering,
    resolve_list_ordering_with_site,
};
use piping_inventory_domain::shared::request_context::RequestContext;

const ORDERING_SETTING: &str = "inventory.display.ordering";

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct InventoryListFieldsQuery {
    pub context: String,
    pub projection: Option<String>,
    pub ordering: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct InventoryListField {
    pub field: String,
    pub label_key: String,
    pub label: Option<String>,
    pub value_type: ListValueType,
    pub category_entity: Option<String>,
    pub sortable: bool,
    pub filterable: bool,
    pub searchable: bool,
    pub filter_operators: Vec<SearchFilterOperator>,
    pub origin: Option<InventoryFieldOrigin>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct InventoryListFieldsResponse {
    pub context: String,
    pub fields: Vec<InventoryListField>,
    pub ordering: Vec<OrderingKey>,
}

fn builtin_list_field(column: &ListColumn) -> InventoryListField {
    InventoryListField {
        field: column.key.to_owned(),
        label_key: column.label_key.to_owned(),
        label: None,
        value_type: column.value_type,
        category_entity: column.fk_entity.map(str::to_owned),
        sortable: true,
        filterable: column.filter.is_some(),
        searchable: false,
        filter_operators: Vec::new(),
        origin: None,
    }
}

fn custom_list_field(
    definition: &CustomFieldDefinition,
    context: &str,
    related: bool,
) -> Option<InventoryListField> {
    let name = &definition.name;
    Some(InventoryListField {
        field: if related {
            format!("site.cf_{name}")
        } else {
            format!("cf_{name}")
        },
        label_key: String::new(),
        label: Some(if definition.label.is_empty() {
            name.clone()
        } else {
            definition.label.clone()
        }),
        value_type: custom_field_scalar_type(definition.field_type)?,
        category_entity: None,
        sortable: true,
        filterable: !related
            && context != "connections"
            && definition.filter_logic != FilterLogic::Disabled,
        searchable: false,
        filter_operators: Vec::new(),
        origin: related.then(|| InventoryFieldOrigin {
            relation: "site".into(),
            object_type: "dcim.site".into(),
            field: format!("cf_{name}"),
        }),
    })
}

pub(crate) fn columns_for_context(context: &str) -> Result<&'static [ListColumn], AppError> {
    match context {
        "connections" => Ok(CONNECTION_TARGET_COLUMNS),
        "dcim.site" => Ok(SITE_COLUMNS),
        "dcim.sitetype" => Ok(SITE_TYPE_COLUMNS),
        "dcim.devicerole" => Ok(DEVICE_ROLE_COLUMNS),
        "dcim.devicetype" => Ok(DEVICE_TYPE_COLUMNS),
        "dcim.device" => Ok(DEVICE_COLUMNS),
        "virtualization.virtualmachine" => Ok(VIRTUAL_MACHINE_COLUMNS),
        _ => Err(AppError::Validation("Unsupported list context".into())),
    }
}

pub(crate) async fn definitions_for_context(
    state: &AppState,
    context: &str,
) -> Result<Vec<CustomFieldDefinition>, AppError> {
    let (app_label, model) = context
        .split_once('.')
        .ok_or_else(|| AppError::Validation("Unsupported list context".into()))?;
    let service = &state.services.custom_field_definitions;
    let id = service
        .resolve_content_type_id(app_label, model)
        .await?
        .ok_or_else(|| AppError::Validation("Unsupported list context".into()))?;
    service.list_for_content_type(id).await
}

pub(crate) async fn connection_ordering_fields(
    state: &AppState,
    request_context: &RequestContext,
    target_visibility: Option<VisibilityPredicate>,
    site_visibility: &VisibilityPredicate,
) -> Result<(Vec<CustomFieldDefinition>, VisibilityPredicate), AppError> {
    let mut definitions = definitions_for_context(state, "dcim.device").await?;
    definitions.extend(definitions_for_context(state, "virtualization.virtualmachine").await?);
    definitions.sort_by_key(|definition| definition.id);
    definitions.dedup_by_key(|definition| definition.id);
    definitions.retain(|definition| custom_field_scalar_type(definition.field_type).is_some());
    visible_host_fields(
        state,
        request_context,
        definitions,
        target_visibility,
        site_visibility,
        None,
    )
    .await
}

pub(crate) async fn connection_site_ordering_fields(
    state: &AppState,
    target_visibility: Option<VisibilityPredicate>,
    host_visibility: &VisibilityPredicate,
    site_visibility: &VisibilityPredicate,
) -> Result<Vec<CustomFieldDefinition>, AppError> {
    let mut definitions = definitions_for_context(state, "dcim.site").await?;
    definitions.retain(|field| {
        !field.is_secret
            && field.ui_visible != UiVisible::Hidden
            && custom_field_scalar_type(field.field_type).is_some()
    });
    let available = state
        .repositories
        .connection_targets
        .available_site_custom_fields(
            &definitions,
            target_visibility,
            host_visibility,
            site_visibility,
        )
        .await?;
    definitions.retain(|field| available.contains(&field.id));
    Ok(definitions)
}

pub(crate) async fn inventory_host_fields(
    state: &AppState,
    request_context: &RequestContext,
    content_type: &str,
    target_visibility: Option<VisibilityPredicate>,
) -> Result<(Vec<CustomFieldDefinition>, VisibilityPredicate), AppError> {
    let kind = match content_type {
        "dcim.device" => ConnectionTargetKindFilter::Device,
        "virtualization.virtualmachine" => ConnectionTargetKindFilter::VirtualMachine,
        _ => return Err(AppError::Validation("Unsupported host context".into())),
    };
    let definitions = definitions_for_context(state, content_type).await?;
    let access = super::search::resolve_search_access(state, request_context, false).await?;
    let site_visibility = access
        .inventory
        .get("dcim.site")
        .unwrap_or(&VisibilityPredicate::Never);
    visible_host_fields(
        state,
        request_context,
        definitions,
        target_visibility,
        site_visibility,
        Some(kind),
    )
    .await
}

async fn visible_host_fields(
    state: &AppState,
    request_context: &RequestContext,
    mut definitions: Vec<CustomFieldDefinition>,
    target_visibility: Option<VisibilityPredicate>,
    site_visibility: &VisibilityPredicate,
    kind: Option<ConnectionTargetKindFilter>,
) -> Result<(Vec<CustomFieldDefinition>, VisibilityPredicate), AppError> {
    let visibility = match resolve_host_custom_field_visibility(state, request_context).await {
        Ok(visibility) => visibility,
        // An unsupported policy cannot grant a descriptor or a sortable value.
        Err(AppError::Validation(_)) => return Ok((Vec::new(), VisibilityPredicate::Never)),
        Err(error) => return Err(error),
    };
    if visibility.is_never() {
        return Ok((Vec::new(), visibility));
    }
    definitions
        .retain(|definition| !definition.is_secret && definition.ui_visible != UiVisible::Hidden);
    let available = state
        .repositories
        .connection_targets
        .available_custom_fields(
            &definitions,
            target_visibility,
            &visibility,
            site_visibility,
            kind,
        )
        .await?;
    definitions.retain(|definition| available.contains(&definition.id));
    Ok((definitions, visibility))
}

async fn inventory_fields_for_request(
    state: &AppState,
    request_context: &RequestContext,
    content_type: &str,
) -> Result<Vec<CustomFieldDefinition>, AppError> {
    if matches!(
        content_type,
        "dcim.device" | "virtualization.virtualmachine"
    ) {
        let visibility = resolve_inventory_connection_target_visibility(state, request_context)
            .await?
            .into_filter();
        Ok(
            inventory_host_fields(state, request_context, content_type, visibility)
                .await?
                .0,
        )
    } else {
        definitions_for_context(state, content_type).await
    }
}

pub(crate) async fn effective_ordering_keys(
    state: &AppState,
    request_context: &RequestContext,
    context: &str,
    raw: Option<&str>,
    columns: &[ListColumn],
    definitions: &[CustomFieldDefinition],
    site_definitions: &[CustomFieldDefinition],
) -> Result<Vec<OrderingKey>, AppError> {
    let explicit = parse_ordering(raw)?;
    let candidates = if explicit.is_some() {
        explicit
    } else {
        saved_ordering_candidates(state, request_context, context).await?
    };
    effective_ordering_from_candidates(
        context,
        raw.is_some(),
        candidates,
        columns,
        definitions,
        site_definitions,
    )
}

fn effective_ordering_from_candidates(
    context: &str,
    explicit: bool,
    candidates: Option<Vec<OrderingKey>>,
    columns: &[ListColumn],
    definitions: &[CustomFieldDefinition],
    site_definitions: &[CustomFieldDefinition],
) -> Result<Vec<OrderingKey>, AppError> {
    if explicit {
        let keys = candidates.unwrap_or_default();
        resolve_list_ordering_with_site(
            &keys,
            columns,
            definitions,
            site_definitions,
            context == "connections",
        )?;
        return Ok(keys);
    }
    if let Some(mut keys) = candidates {
        let mut seen = std::collections::HashSet::new();
        keys.retain(|key| {
            seen.insert(key.field.clone())
                && resolve_list_ordering_with_site(
                    std::slice::from_ref(key),
                    columns,
                    definitions,
                    site_definitions,
                    context == "connections",
                )
                .is_ok()
        });
        return Ok(keys);
    }
    let field = if context == "dcim.devicetype" {
        "model"
    } else {
        "name"
    };
    let keys = vec![OrderingKey {
        field: field.into(),
        direction: OrderingDirection::Asc,
        category_value_ids: Vec::new(),
    }];
    resolve_list_ordering_with_site(
        &keys,
        columns,
        definitions,
        site_definitions,
        context == "connections",
    )?;
    Ok(keys)
}

pub(crate) async fn prepare_inventory_ordering(
    state: &AppState,
    request_context: &RequestContext,
    content_type: &str,
    raw: Option<&str>,
    columns: &[ListColumn],
) -> Result<ListOrdering, AppError> {
    let definitions = inventory_fields_for_request(state, request_context, content_type).await?;
    let keys = effective_ordering_keys(
        state,
        request_context,
        content_type,
        raw,
        columns,
        &definitions,
        &[],
    )
    .await?;
    resolve_list_ordering(&keys, columns, &definitions)
}

async fn resolve_fields(
    state: &AppState,
    request_context: &RequestContext,
    context: String,
) -> Result<InventoryListFieldsResponse, AppError> {
    let search_type = SearchObjectType::ALL
        .into_iter()
        .find(|kind| kind.token() == context);
    let search_fields = if context == "connections" {
        let target_visibility =
            resolve_connection_target_visibility(state, request_context).await?;
        if matches!(
            target_visibility,
            crate::api::connection_target_visibility::ConnectionTargetVisibility::None
        ) {
            return Err(AppError::Forbidden("Access denied".into()));
        }
        let access = super::search::resolve_search_access(state, request_context, false).await?;
        let host_visibility =
            match resolve_host_custom_field_visibility(state, request_context).await {
                Ok(value) => value,
                Err(AppError::Validation(_)) => VisibilityPredicate::Never,
                Err(error) => return Err(error),
            };
        let site_visibility = access
            .inventory
            .get("dcim.site")
            .cloned()
            .unwrap_or(VisibilityPredicate::Never);
        let definitions = super::search::search_definitions(
            state,
            &[SearchObjectType::Device, SearchObjectType::VirtualMachine],
        )
        .await?;
        let filters = piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::connection_target_repository::ConnectionTargetFilters {
            visibility: target_visibility.into_filter(),
            custom_field_visibility: Some(host_visibility),
            site_visibility: Some(site_visibility),
            ..Default::default()
        };
        search_repository::connection_fields(&state.db_pool, &access, &definitions, &filters)
            .await?
    } else if let Some(kind) = search_type {
        let access = super::search::search_access(state, request_context).await?;
        let definitions = super::search::search_definitions(state, &[kind]).await?;
        search_repository::fields(&state.db_pool, &access, &[kind], &definitions).await?
    } else {
        Vec::new()
    };
    if matches!(
        context.as_str(),
        "ipam.ipaddress" | "ipam.prefix" | "tenancy.tenant"
    ) {
        return Ok(InventoryListFieldsResponse {
            context,
            fields: search_fields
                .into_iter()
                .map(|field| InventoryListField {
                    field: field.field,
                    label_key: field.label_key,
                    label: field.label,
                    value_type: field.value_type,
                    category_entity: None,
                    sortable: false,
                    filterable: false,
                    searchable: field.searchable,
                    filter_operators: field.filter_operators,
                    origin: field.origin,
                })
                .collect(),
            ordering: Vec::new(),
        });
    }
    let columns = columns_for_context(&context)?;
    let (definitions, site_definitions) = if context == "connections" {
        let visibility = resolve_connection_target_visibility(state, request_context).await?;
        if matches!(
            visibility,
            crate::api::connection_target_visibility::ConnectionTargetVisibility::None
        ) {
            return Err(AppError::Forbidden("Access denied".into()));
        }
        let visibility = visibility.into_filter();
        let access = super::search::resolve_search_access(state, request_context, false).await?;
        let site_visibility = access
            .inventory
            .get("dcim.site")
            .unwrap_or(&VisibilityPredicate::Never);
        let (definitions, host_visibility) =
            connection_ordering_fields(state, request_context, visibility.clone(), site_visibility)
                .await?;
        let site_definitions =
            connection_site_ordering_fields(state, visibility, &host_visibility, site_visibility)
                .await?;
        (definitions, site_definitions)
    } else {
        crate::api::permission_helpers::ensure_access(
            state,
            request_context,
            Action::Read,
            ResourceType::Inventory,
        )
        .await?;
        (
            inventory_fields_for_request(state, request_context, &context).await?,
            Vec::new(),
        )
    };
    let ordering = effective_ordering_keys(
        state,
        request_context,
        &context,
        None,
        columns,
        &definitions,
        &site_definitions,
    )
    .await?;
    let mut fields: Vec<InventoryListField> = columns
        .iter()
        .filter(|column| column.sort_sql.is_some())
        .map(builtin_list_field)
        .collect();
    fields.extend(
        definitions
            .iter()
            .filter(|definition| !definition.is_secret)
            .filter(|definition| {
                search_type.is_none()
                    || search_fields
                        .iter()
                        .any(|field| field.field == format!("cf_{}", definition.name))
            })
            .filter_map(|definition| custom_list_field(definition, &context, false)),
    );
    fields.extend(
        site_definitions
            .iter()
            .filter_map(|definition| custom_list_field(definition, &context, true)),
    );
    for search_field in search_fields {
        if context == "connections"
            && let Some(name) = search_field.field.strip_prefix("cf_")
            && !definitions.iter().any(|definition| definition.name == name)
        {
            continue;
        }
        if let Some(field) = fields
            .iter_mut()
            .find(|field| field.field == search_field.field)
        {
            field.searchable = search_field.searchable;
            field.filter_operators = search_field.filter_operators;
            field.origin = search_field.origin;
        } else {
            let related_site_builtin = context == "connections"
                && search_field
                    .field
                    .strip_prefix("site.")
                    .is_some_and(|name| {
                        piping_inventory_domain::inventory::domain::search::SITE_SCALAR_FIELDS
                            .iter()
                            .any(|(field, _, _)| *field == name)
                    });
            fields.push(InventoryListField {
                field: search_field.field,
                label_key: search_field.label_key,
                label: search_field.label,
                value_type: search_field.value_type,
                category_entity: None,
                sortable: related_site_builtin,
                filterable: false,
                searchable: search_field.searchable,
                filter_operators: search_field.filter_operators,
                origin: search_field.origin,
            });
        }
    }
    Ok(InventoryListFieldsResponse {
        context,
        fields,
        ordering,
    })
}

fn requested_custom_field_names(
    keys: &[OrderingKey],
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let mut host_cfs = std::collections::HashSet::new();
    let mut site_cfs = std::collections::HashSet::new();
    for key in keys {
        if let Some(name) = key.field.strip_prefix("site.cf_") {
            site_cfs.insert(name.to_string());
        } else if let Some(name) = key.field.strip_prefix("cf_") {
            host_cfs.insert(name.to_string());
        }
    }
    (host_cfs, site_cfs)
}

async fn saved_ordering_candidates(
    state: &AppState,
    request_context: &RequestContext,
    context: &str,
) -> Result<Option<Vec<OrderingKey>>, AppError> {
    let value = if let Some(user_id) = request_context.user_id {
        state
            .services
            .settings
            .get_effective(user_id, ORDERING_SETTING)
            .await?
            .value
    } else {
        state
            .services
            .settings
            .list_instance_defaults()
            .await?
            .into_iter()
            .find(|setting| setting.key == ORDERING_SETTING)
            .map(|setting| setting.value)
    };
    if let Some(saved) = value
        .as_ref()
        .and_then(|value| value.get("contexts"))
        .and_then(|contexts| contexts.get(context))
        && let Ok(Some(mut keys)) = parse_ordering(Some(&saved.to_string()))
    {
        keys.truncate(8);
        return Ok(Some(keys));
    }
    Ok(None)
}

/// Tree group dimensions accepted by `GET /api/v1/connections/targets?group_order=...`.
pub(crate) const CONNECTION_GROUP_DIMENSIONS: &[&str] = &[
    "region",
    "site",
    "tenant",
    "role",
    "cluster",
    "deviceType",
    "platform",
    "status",
];

pub(crate) fn parse_connection_group_order(
    raw: Option<&str>,
) -> Result<Option<Vec<String>>, AppError> {
    let Some(raw) = raw.map(str::trim) else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut groups = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for part in raw.split(',') {
        let name = part.trim();
        if !CONNECTION_GROUP_DIMENSIONS.contains(&name) {
            return Err(AppError::Validation(format!(
                "Unsupported connection group_order dimension: {name}"
            )));
        }
        if seen.insert(name) {
            groups.push(name.to_string());
        }
    }
    Ok(Some(groups))
}

/// Prefix tree group dimensions before the caller's effective ordering so
/// first-seen tree buckets match server sibling order. Related `site.*` keys
/// precede `site`.
pub(crate) fn apply_connection_group_order(
    ordering: &[OrderingKey],
    groups: &[String],
) -> Vec<OrderingKey> {
    let mut result = Vec::with_capacity(groups.len() + ordering.len());
    let mut used = std::collections::HashSet::new();
    for group in groups {
        if group == "site" {
            for key in ordering {
                if key.field.starts_with("site.") && used.insert(key.field.clone()) {
                    result.push(key.clone());
                }
            }
        }
        if used.insert(group.clone()) {
            if let Some(existing) = ordering.iter().find(|key| key.field == *group) {
                result.push(existing.clone());
            } else {
                result.push(OrderingKey {
                    field: group.clone(),
                    direction: OrderingDirection::Asc,
                    category_value_ids: Vec::new(),
                });
            }
        }
    }
    for key in ordering {
        if used.insert(key.field.clone()) {
            result.push(key.clone());
        }
    }
    result
}

/// Resolves effective connection list ordering while skipping full-dataset
/// custom-field applicability scans whenever the requested/saved ordering
/// references no `cf_*` or `site.cf_*` keys. Supplying `group_order` uses the
/// visible ordering projection before adding group prefixes. Even with no
/// groups, saved links can contain keys that are no longer available.
pub(crate) async fn resolve_connection_list_ordering(
    state: &AppState,
    request_context: &RequestContext,
    raw_ordering: Option<&str>,
    group_order: Option<&[String]>,
    target_visibility: Option<VisibilityPredicate>,
    site_visibility: &VisibilityPredicate,
    search_access: &InventorySearchAccess,
) -> Result<(ListOrdering, VisibilityPredicate, Vec<OrderingKey>), AppError> {
    let resolved = resolve_connection_ordering(
        state,
        request_context,
        raw_ordering,
        target_visibility,
        site_visibility,
        group_order.is_some().then_some(search_access),
    )
    .await?;
    let ordering = if let Some(groups) = group_order.filter(|groups| !groups.is_empty()) {
        let grouped = apply_connection_group_order(&resolved.keys, groups);
        resolve_list_ordering_with_site(
            &grouped,
            CONNECTION_TARGET_COLUMNS,
            &resolved.definitions,
            &resolved.site_definitions,
            true,
        )?
    } else {
        resolved.ordering
    };
    Ok((ordering, resolved.field_visibility, resolved.keys))
}

struct ResolvedConnectionOrdering {
    ordering: ListOrdering,
    field_visibility: VisibilityPredicate,
    keys: Vec<OrderingKey>,
    definitions: Vec<CustomFieldDefinition>,
    site_definitions: Vec<CustomFieldDefinition>,
}

async fn resolve_connection_ordering(
    state: &AppState,
    request_context: &RequestContext,
    raw_ordering: Option<&str>,
    target_visibility: Option<VisibilityPredicate>,
    site_visibility: &VisibilityPredicate,
    visible_order_access: Option<&InventorySearchAccess>,
) -> Result<ResolvedConnectionOrdering, AppError> {
    let field_visibility = match resolve_host_custom_field_visibility(state, request_context).await
    {
        Ok(visibility) => visibility,
        Err(AppError::Validation(_)) => VisibilityPredicate::Never,
        Err(error) => return Err(error),
    };

    let candidate_keys = if let Some(explicit) = parse_ordering(raw_ordering)? {
        Some(explicit)
    } else {
        saved_ordering_candidates(state, request_context, "connections").await?
    };

    let (requested_host_cfs, requested_site_cfs) =
        requested_custom_field_names(candidate_keys.as_deref().unwrap_or_default());

    let definitions = if requested_host_cfs.is_empty() || field_visibility.is_never() {
        Vec::new()
    } else {
        let mut defs = definitions_for_context(state, "dcim.device").await?;
        defs.extend(definitions_for_context(state, "virtualization.virtualmachine").await?);
        defs.sort_by_key(|d| d.id);
        defs.dedup_by_key(|d| d.id);
        defs.retain(|d| {
            !d.is_secret
                && d.ui_visible != UiVisible::Hidden
                && custom_field_scalar_type(d.field_type).is_some()
                && requested_host_cfs.contains(&d.name)
        });
        if defs.is_empty() {
            Vec::new()
        } else {
            let available = state
                .repositories
                .connection_targets
                .available_custom_fields(
                    &defs,
                    target_visibility.clone(),
                    &field_visibility,
                    site_visibility,
                    None,
                )
                .await?;
            defs.retain(|d| available.contains(&d.id));
            defs
        }
    };

    let site_definitions = if requested_site_cfs.is_empty()
        || field_visibility.is_never()
        || site_visibility.is_never()
    {
        Vec::new()
    } else {
        let mut defs = definitions_for_context(state, "dcim.site").await?;
        defs.retain(|d| {
            !d.is_secret
                && d.ui_visible != UiVisible::Hidden
                && custom_field_scalar_type(d.field_type).is_some()
                && requested_site_cfs.contains(&d.name)
        });
        if defs.is_empty() {
            Vec::new()
        } else {
            let available = state
                .repositories
                .connection_targets
                .available_site_custom_fields(
                    &defs,
                    target_visibility.clone(),
                    &field_visibility,
                    site_visibility,
                )
                .await?;
            defs.retain(|d| available.contains(&d.id));
            defs
        }
    };

    let keys = if let Some(access) = visible_order_access {
        let mut keys = candidate_keys.unwrap_or_else(|| {
            vec![OrderingKey {
                field: "name".into(),
                direction: OrderingDirection::Asc,
                category_value_ids: Vec::new(),
            }]
        });
        let needs_site = keys.iter().any(|key| {
            key.field.strip_prefix("site.").is_some_and(|name| {
                piping_inventory_domain::inventory::domain::search::SITE_SCALAR_FIELDS
                    .iter()
                    .any(|(field, _, _)| *field == name)
            })
        });
        let site_available = if needs_site {
            let filters = piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::connection_target_repository::ConnectionTargetFilters {
                visibility: target_visibility,
                custom_field_visibility: Some(field_visibility.clone()),
                site_visibility: Some(site_visibility.clone()),
                ..Default::default()
            };
            search_repository::connection_has_visible_site(&state.db_pool, access, &filters).await?
        } else {
            false
        };
        let mut seen = std::collections::HashSet::new();
        keys.retain(|key| {
            seen.insert(key.field.clone())
                && (!key.field.starts_with("site.")
                    || key.field.starts_with("site.cf_")
                    || site_available)
                && resolve_list_ordering_with_site(
                    std::slice::from_ref(key),
                    CONNECTION_TARGET_COLUMNS,
                    &definitions,
                    &site_definitions,
                    true,
                )
                .is_ok()
        });
        keys
    } else {
        effective_ordering_from_candidates(
            "connections",
            raw_ordering.is_some(),
            candidate_keys,
            CONNECTION_TARGET_COLUMNS,
            &definitions,
            &site_definitions,
        )?
    };
    let ordering = resolve_list_ordering_with_site(
        &keys,
        CONNECTION_TARGET_COLUMNS,
        &definitions,
        &site_definitions,
        true,
    )?;
    Ok(ResolvedConnectionOrdering {
        ordering,
        field_visibility,
        keys,
        definitions,
        site_definitions,
    })
}

async fn resolve_ordering_projection(
    state: &AppState,
    request_context: &RequestContext,
    raw: Option<&str>,
) -> Result<InventoryListFieldsResponse, AppError> {
    let visibility = resolve_connection_target_visibility(state, request_context).await?;
    if matches!(
        visibility,
        crate::api::connection_target_visibility::ConnectionTargetVisibility::None
    ) {
        return Err(AppError::Forbidden("Access denied".into()));
    }
    let access = super::search::resolve_search_access(state, request_context, false).await?;
    let site_visibility = access
        .inventory
        .get("dcim.site")
        .unwrap_or(&VisibilityPredicate::Never);
    let resolved = resolve_connection_ordering(
        state,
        request_context,
        raw,
        visibility.into_filter(),
        site_visibility,
        Some(&access),
    )
    .await?;
    let fields = resolved
        .keys
        .iter()
        .filter_map(|key| {
            if let Some(column) = CONNECTION_TARGET_COLUMNS
                .iter()
                .find(|column| column.key == key.field)
            {
                return Some(builtin_list_field(column));
            }
            let (name, definitions, related) =
                if let Some(name) = key.field.strip_prefix("site.cf_") {
                    (name, &resolved.site_definitions, true)
                } else if let Some(name) = key.field.strip_prefix("cf_") {
                    (name, &resolved.definitions, false)
                } else {
                    let name = key.field.strip_prefix("site.")?;
                    let (_, _, value_type) =
                        piping_inventory_domain::inventory::domain::search::SITE_SCALAR_FIELDS
                            .iter()
                            .find(|(field, _, _)| *field == name)?;
                    return Some(InventoryListField {
                        field: key.field.clone(),
                        label_key: if name == "name" {
                            "inventory.resources.fields.site".into()
                        } else if name == "status" {
                            "status".into()
                        } else {
                            format!("inventory.resources.fields.{name}")
                        },
                        label: None,
                        value_type: *value_type,
                        category_entity: None,
                        sortable: true,
                        filterable: false,
                        searchable: false,
                        filter_operators: Vec::new(),
                        origin: Some(InventoryFieldOrigin {
                            relation: "site".into(),
                            object_type: "dcim.site".into(),
                            field: name.into(),
                        }),
                    });
                };
            let definition = definitions
                .iter()
                .find(|definition| definition.name == name)?;
            custom_list_field(definition, "connections", related)
        })
        .collect();
    Ok(InventoryListFieldsResponse {
        context: "connections".into(),
        fields,
        ordering: resolved.keys,
    })
}

#[utoipa::path(get, path = "/api/v1/inventory/list-fields", tag = "inventory", params(InventoryListFieldsQuery), responses(
    (status = 200, description = "Available list fields and effective ordering", body = InventoryListFieldsResponse),
    (status = "4XX", description = "Field descriptors unavailable", body = crate::api::rest::error_mapping::ApiErrorResponse),
    (status = "5XX", description = "Field descriptor lookup failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
))]
pub async fn list_inventory_fields(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<InventoryListFieldsQuery>,
) -> axum::response::Response {
    let context = build_request_context(&request_id, auth_context, &headers);
    let result = match query.projection.as_deref() {
        None if query.ordering.is_none() => resolve_fields(&state, &context, query.context).await,
        Some("ordering") if query.context == "connections" => {
            resolve_ordering_projection(&state, &context, query.ordering.as_deref()).await
        }
        _ => Err(AppError::Validation(
            "Unsupported list fields projection".into(),
        )),
    };
    match result {
        Ok(fields) => Json(fields).into_response(),
        Err(error) => handle_app_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_custom_field_names_skips_builtin_keys_and_splits_host_and_site_cfs() {
        let builtin = vec![
            OrderingKey {
                field: "name".into(),
                direction: OrderingDirection::Asc,
                category_value_ids: vec![],
            },
            OrderingKey {
                field: "site.name".into(),
                direction: OrderingDirection::Desc,
                category_value_ids: vec![],
            },
        ];
        let (host, site) = requested_custom_field_names(&builtin);
        assert!(host.is_empty());
        assert!(site.is_empty());

        let mixed = vec![
            OrderingKey {
                field: "cf_rack_tier".into(),
                direction: OrderingDirection::Asc,
                category_value_ids: vec![],
            },
            OrderingKey {
                field: "site.cf_region_code".into(),
                direction: OrderingDirection::Desc,
                category_value_ids: vec![],
            },
        ];
        let (host, site) = requested_custom_field_names(&mixed);
        assert!(host.contains("rack_tier") && host.len() == 1);
        assert!(site.contains("region_code") && site.len() == 1);
    }

    #[test]
    fn parse_and_apply_connection_group_order_matches_workspace_contract() {
        let groups = parse_connection_group_order(Some("region, site, role, deviceType, region"))
            .expect("valid groups")
            .expect("some groups");
        assert_eq!(groups, vec!["region", "site", "role", "deviceType"]);
        assert!(parse_connection_group_order(Some("unknown_dim")).is_err());

        let ordering = vec![
            OrderingKey {
                field: "site.cf_code".into(),
                direction: OrderingDirection::Desc,
                category_value_ids: vec![],
            },
            OrderingKey {
                field: "role".into(),
                direction: OrderingDirection::Desc,
                category_value_ids: vec![],
            },
            OrderingKey {
                field: "name".into(),
                direction: OrderingDirection::Asc,
                category_value_ids: vec![],
            },
        ];
        let grouped = apply_connection_group_order(&ordering, &groups);
        let fields: Vec<&str> = grouped.iter().map(|key| key.field.as_str()).collect();
        assert_eq!(
            fields,
            vec!["region", "site.cf_code", "site", "role", "deviceType", "name"]
        );
        assert!(matches!(grouped[1].direction, OrderingDirection::Desc));
        assert!(matches!(grouped[3].direction, OrderingDirection::Desc));

        let empty_grouped = apply_connection_group_order(&[], &groups);
        let empty_fields: Vec<&str> = empty_grouped.iter().map(|key| key.field.as_str()).collect();
        assert_eq!(empty_fields, vec!["region", "site", "role", "deviceType"]);
    }
}
