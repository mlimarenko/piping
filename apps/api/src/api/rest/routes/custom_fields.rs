//! REST surface for custom-field definitions and their choice sets.
//!
//! Definitions are admin-managed inventory schema, so every operation is gated
//! on `ResourceType::Inventory` (the closest existing admin resource) with the
//! matching CRUD `Action`. Per-entity custom-field VALUES are surfaced on the
//! inventory entity responses themselves; the only value endpoint here is the
//! audited per-entity secret reveal.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

use crate::api::connection_target_visibility::{
    InventoryReadPolicyContext, InventoryReadVisibility, resolve_host_custom_field_visibility,
    resolve_inventory_connection_target_visibility, resolve_inventory_read_context,
};
use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, Query, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::inventory::association_access::{
    HostVisibility, resolve_inventory_type_read_predicate,
};
use crate::api::rest::routes::inventory::list_fields::{
    definitions_for_context, inventory_host_fields,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, Facet, ResourceType, VisibilityPredicate};
use piping_inventory_domain::audit::domain::{AuditContext, AuditEvent, AuditOutcome};
use piping_inventory_domain::custom_fields::CustomFieldChoiceSetRepository;
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldApplicability, CustomFieldApplicabilityPatch,
};
use piping_inventory_domain::custom_fields::{
    CUSTOM_FIELD_CHOICE_SET_COLUMNS, CUSTOM_FIELD_DEFINITION_COLUMNS, Choice, CustomFieldChoiceSet,
    CustomFieldChoiceSetListFilter, CustomFieldDefinition, CustomFieldDefinitionListFilter,
    FilterLogic, NewCustomFieldChoiceSet, NewCustomFieldDefinition, UiEditable, UiVisible,
    UpdateCustomFieldChoiceSet, UpdateCustomFieldDefinition,
};
use piping_inventory_domain::inventory::domain::content_type;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::content_type_lookup::CONTENT_TYPE_COLUMNS;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::object_ref_resolver::object_ref_visibility_columns;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::visibility_sql::push_visibility_expr;
use piping_inventory_domain::shared::list_query::{SortSpec, parse_csv_strings, parse_csv_uuids};
use piping_inventory_domain::shared::pagination::normalize_page;
use piping_inventory_domain::shared::request_context::RequestContext;
use piping_inventory_domain::errors::AppError;
use sqlx::{Postgres, QueryBuilder, Row};

// ── DTOs ──────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct CustomFieldDefinitionListQuery {
    /// JSON-encoded proposed inventory subject; filters definitions before pagination.
    pub subject: Option<String>,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub field_type: Option<String>,
    pub group_name: Option<String>,
    pub ui_visible: Option<String>,
    pub ui_editable: Option<String>,
    pub filter_logic: Option<String>,
    pub choice_set_id: Option<String>,
    pub related_object_type_id: Option<String>,
    pub object_type_id: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CustomFieldSubject {
    pub content_type: String,
    pub site_id: Option<Uuid>,
    pub site_type_id: Option<Uuid>,
    pub device_role_id: Option<Uuid>,
    pub device_type_id: Option<Uuid>,
}

async fn resolve_field_subject(
    state: &AppState,
    request_context: &RequestContext,
    raw: &str,
) -> Result<
    (
        Uuid,
        piping_inventory_domain::custom_fields::domain::ApplicabilityContext,
    ),
    AppError,
> {
    use piping_inventory_domain::custom_fields::domain::ApplicabilityContext;
    if raw.len() > 4096 {
        return Err(AppError::Validation(
            "Custom-field subject is too large".into(),
        ));
    }
    let subject: CustomFieldSubject = serde_json::from_str(raw)
        .map_err(|_| AppError::Validation("Invalid custom-field subject".into()))?;
    let native =
        piping_inventory_domain::inventory::domain::content_type::by_token(&subject.content_type)
            .filter(|_| supports_custom_fields_scope(&subject.content_type))
            .ok_or_else(|| AppError::Validation("Unsupported custom-field subject".into()))?;
    let content_type_id = state
        .services
        .custom_field_definitions
        .resolve_content_type_id(native.app_label, native.model)
        .await?
        .ok_or_else(|| AppError::Validation("Unsupported custom-field subject".into()))?;
    match subject.content_type.as_str() {
        "dcim.site"
            if subject.site_id.is_none()
                && subject.device_role_id.is_none()
                && subject.device_type_id.is_none() => {}
        "dcim.device" if subject.site_type_id.is_none() => {}
        "virtualization.virtualmachine"
            if subject.site_type_id.is_none() && subject.device_type_id.is_none() => {}
        _ if subject.site_id.is_none()
            && subject.site_type_id.is_none()
            && subject.device_role_id.is_none()
            && subject.device_type_id.is_none() => {}
        _ => {
            return Err(AppError::Validation(
                "Relations do not belong to this custom-field subject".into(),
            ));
        }
    }
    let mut scope = EntityReadScope::resolve(state, request_context).await?;
    for (id, kind) in [
        (subject.site_id, InventoryEntityKind::Site),
        (subject.site_type_id, InventoryEntityKind::SiteType),
        (subject.device_role_id, InventoryEntityKind::DeviceRole),
        (subject.device_type_id, InventoryEntityKind::DeviceType),
    ] {
        if let Some(id) = id {
            ensure_field_subject_relation(state, request_context, &mut scope, kind, id).await?;
        }
    }
    let site_type_id = if let Some(site_id) = subject.site_id {
        // The Site relation above already passed the caller's typed read
        // boundary, so this metadata lookup decides no authority of its own.
        let site_type_id = persisted_site_type_id(state, site_id).await?;
        if let Some(id) = site_type_id {
            ensure_field_subject_relation(
                state,
                request_context,
                &mut scope,
                InventoryEntityKind::SiteType,
                id,
            )
            .await?;
        }
        site_type_id
    } else {
        subject.site_type_id
    };
    Ok((
        content_type_id,
        ApplicabilityContext {
            site_type_id,
            device_role_id: subject.device_role_id,
            device_type_id: subject.device_type_id,
        },
    ))
}

/// One request's typed `Read × Inventory` boundary, shared by every entity kind
/// a custom-field subject names. The connection-target leg is resolved at most
/// once, so a subject with several relations pays for one host projection.
struct EntityReadScope {
    policy_context: InventoryReadPolicyContext,
    host_visibility: HostVisibility,
}

impl EntityReadScope {
    async fn resolve(state: &AppState, context: &RequestContext) -> Result<Self, AppError> {
        Ok(Self {
            policy_context: resolve_inventory_read_context(state, context).await?,
            host_visibility: HostVisibility::default(),
        })
    }

    /// The row predicate for one entity kind. A request with no applicable
    /// Inventory read grant is refused the way a native detail read refuses it;
    /// a grant that admits no row is left to the row query, which then reports
    /// the entity as missing rather than as forbidden.
    async fn row_predicate(
        &mut self,
        state: &AppState,
        context: &RequestContext,
        kind: InventoryEntityKind,
    ) -> Result<VisibilityPredicate, AppError> {
        let token = kind.content_type_token();
        let policy = content_type::inventory_type_policy(token)
            .ok_or_else(|| AppError::Validation("Unsupported custom-field subject".into()))?;
        let facets = declared_read_facets(&policy);
        if !matches!(
            self.policy_context.compile(token, &facets)?,
            InventoryReadVisibility::Filtered(_)
        ) {
            return Err(AppError::Forbidden("Access denied".to_string()));
        }
        resolve_inventory_type_read_predicate(
            state,
            context,
            &self.policy_context,
            &mut self.host_visibility,
            token,
        )
        .await
    }
}

/// The facets a type's declared projection exposes, derived from the canonical
/// content-type policy rather than restated here.
fn declared_read_facets(
    policy: &piping_inventory_domain::inventory::domain::content_type::ResolvedInventoryTypePolicy,
) -> Vec<Facet> {
    policy
        .attribute_keys
        .iter()
        .filter_map(|key| Facet::from_attribute_key(key))
        .collect()
}

async fn ensure_field_subject_relation(
    state: &AppState,
    request_context: &RequestContext,
    scope: &mut EntityReadScope,
    kind: InventoryEntityKind,
    id: Uuid,
) -> Result<(), AppError> {
    let predicate = scope.row_predicate(state, request_context, kind).await?;
    fetch_visible_entity_row(state, kind, id, &predicate)
        .await
        .map(|_| ())
}

/// The persisted site type of a Site row whose typed read already passed. This
/// is metadata for applicability only: it authorizes nothing, and it is reached
/// only for an admitted row.
async fn persisted_site_type_id(state: &AppState, site_id: Uuid) -> Result<Option<Uuid>, AppError> {
    let site = content_type::by_token(CONTENT_TYPE_SITE)
        .ok_or_else(|| AppError::Internal("Site content type is not registered".into()))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT t.site_type_id FROM ");
    query.push(site.table).push(" t WHERE t.id = ");
    query.push_bind(site_id);
    let site_type_id: Option<Uuid> = query
        .build_query_scalar()
        .fetch_optional(&state.db_pool)
        .await
        .map_err(|error| AppError::Database(format!("Failed to read site applicability: {error}")))?
        .flatten();
    Ok(site_type_id)
}

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ChoiceSetListQuery {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
    pub search: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams, utoipa::ToSchema)]
#[into_params(parameter_in = Query)]
pub struct ContentTypeListQuery {
    pub sort: Option<String>,
    pub order: Option<String>,
    pub app_label: Option<String>,
    pub model: Option<String>,
}

/// A custom-field definition as returned to clients.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CustomFieldDefinitionResponse {
    pub id: Uuid,
    pub name: String,
    pub label: String,
    /// One of the 13 NetBox field types (`text`, `integer`, `select`, ...).
    pub field_type: String,
    pub description: String,
    pub group_name: String,
    pub required: bool,
    pub enforce_unique: bool,
    pub is_secret: bool,
    pub default_value: Option<Value>,
    pub weight: i32,
    pub validation_minimum: Option<f64>,
    pub validation_maximum: Option<f64>,
    pub validation_regex: String,
    pub validation_schema: Option<Value>,
    pub choice_set_id: Option<Uuid>,
    pub related_object_type_id: Option<Uuid>,
    pub related_object_filter: Option<Value>,
    /// `always` / `if-set` / `hidden`.
    pub ui_visible: String,
    /// `yes` / `no` / `hidden`.
    pub ui_editable: String,
    pub is_cloneable: bool,
    pub search_weight: i32,
    /// `disabled` / `loose` / `exact`.
    pub filter_logic: String,
    /// Inventory `content_type` ids this field is scoped to.
    pub object_types: Vec<Uuid>,
    pub applicability: CustomFieldApplicability,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CustomFieldDefinitionListResponse {
    pub items: Vec<CustomFieldDefinitionResponse>,
    pub total: u64,
    pub limit: u32,
    pub offset: u32,
}

impl From<CustomFieldDefinition> for CustomFieldDefinitionResponse {
    fn from(def: CustomFieldDefinition) -> Self {
        Self {
            id: def.id,
            name: def.name,
            label: def.label,
            field_type: def.field_type.as_str().to_string(),
            description: def.description,
            group_name: def.group_name,
            required: def.required,
            enforce_unique: def.enforce_unique,
            is_secret: def.is_secret,
            default_value: def.default_value,
            weight: def.weight,
            validation_minimum: def.validation_minimum,
            validation_maximum: def.validation_maximum,
            validation_regex: def.validation_regex,
            validation_schema: def.validation_schema,
            choice_set_id: def.choice_set_id,
            related_object_type_id: def.related_object_type_id,
            related_object_filter: def.related_object_filter,
            ui_visible: def.ui_visible.as_str().to_string(),
            ui_editable: def.ui_editable.as_str().to_string(),
            is_cloneable: def.is_cloneable,
            search_weight: def.search_weight,
            filter_logic: def.filter_logic.as_str().to_string(),
            object_types: def.object_types,
            applicability: def.applicability,
            created_at: def.created_at,
            updated_at: def.updated_at,
        }
    }
}

/// Create payload for a custom-field definition.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CustomFieldDefinitionCreatePayload {
    pub name: String,
    pub label: String,
    pub field_type: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub group_name: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub enforce_unique: bool,
    #[serde(default)]
    pub is_secret: bool,
    pub default_value: Option<Value>,
    #[serde(default)]
    pub weight: i32,
    pub validation_minimum: Option<f64>,
    pub validation_maximum: Option<f64>,
    #[serde(default)]
    pub validation_regex: String,
    pub validation_schema: Option<Value>,
    pub choice_set_id: Option<Uuid>,
    pub related_object_type_id: Option<Uuid>,
    pub related_object_filter: Option<Value>,
    /// `always` / `if-set` / `hidden`. Defaults to `always`.
    pub ui_visible: Option<String>,
    /// `yes` / `no` / `hidden`. Defaults to `yes`.
    pub ui_editable: Option<String>,
    #[serde(default = "default_true")]
    pub is_cloneable: bool,
    #[serde(default)]
    pub search_weight: i32,
    /// `disabled` / `loose` / `exact`. Defaults to `loose`.
    pub filter_logic: Option<String>,
    #[serde(default)]
    pub object_types: Vec<Uuid>,
    #[serde(default)]
    pub applicability: CustomFieldApplicability,
}

/// Patch payload for a custom-field definition. Absent fields are unchanged.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct CustomFieldDefinitionUpdatePayload {
    pub label: Option<String>,
    pub field_type: Option<String>,
    pub description: Option<String>,
    pub group_name: Option<String>,
    pub required: Option<bool>,
    pub enforce_unique: Option<bool>,
    pub is_secret: Option<bool>,
    pub default_value: Option<Option<Value>>,
    pub weight: Option<i32>,
    pub validation_minimum: Option<Option<f64>>,
    pub validation_maximum: Option<Option<f64>>,
    pub validation_regex: Option<String>,
    pub validation_schema: Option<Option<Value>>,
    pub choice_set_id: Option<Option<Uuid>>,
    pub related_object_type_id: Option<Option<Uuid>>,
    pub related_object_filter: Option<Option<Value>>,
    pub ui_visible: Option<String>,
    pub ui_editable: Option<String>,
    pub is_cloneable: Option<bool>,
    pub search_weight: Option<i32>,
    pub filter_logic: Option<String>,
    pub object_types: Option<Vec<Uuid>>,
    pub applicability: Option<CustomFieldApplicabilityPatch>,
}

/// A `{value, label}` choice option.
#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ChoiceDto {
    pub value: String,
    pub label: String,
}

impl From<Choice> for ChoiceDto {
    fn from(choice: Choice) -> Self {
        Self {
            value: choice.value,
            label: choice.label,
        }
    }
}

impl From<ChoiceDto> for Choice {
    fn from(dto: ChoiceDto) -> Self {
        Self {
            value: dto.value,
            label: dto.label,
        }
    }
}

/// A custom-field choice set as returned to clients.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ChoiceSetResponse {
    pub id: Uuid,
    pub name: String,
    pub description: String,
    pub extra_choices: Vec<ChoiceDto>,
    pub order_alphabetically: bool,
    pub choice_colors: BTreeMap<String, String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ChoiceSetListResponse {
    pub items: Vec<ChoiceSetResponse>,
    pub total: u64,
    pub limit: u32,
    pub offset: u32,
}

impl From<CustomFieldChoiceSet> for ChoiceSetResponse {
    fn from(set: CustomFieldChoiceSet) -> Self {
        Self {
            id: set.id,
            name: set.name,
            description: set.description,
            extra_choices: set.extra_choices.into_iter().map(ChoiceDto::from).collect(),
            order_alphabetically: set.order_alphabetically,
            choice_colors: set.choice_colors,
            created_at: set.created_at,
            updated_at: set.updated_at,
        }
    }
}

/// Create payload for a choice set.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChoiceSetCreatePayload {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub extra_choices: Vec<ChoiceDto>,
    #[serde(default)]
    pub order_alphabetically: bool,
    #[serde(default)]
    pub choice_colors: BTreeMap<String, String>,
}

/// Patch payload for a choice set. Absent fields are unchanged.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChoiceSetUpdatePayload {
    pub name: Option<String>,
    pub description: Option<String>,
    pub extra_choices: Option<Vec<ChoiceDto>>,
    pub order_alphabetically: Option<bool>,
    pub choice_colors: Option<BTreeMap<String, String>>,
}

/// A seeded inventory content type, as offered to the custom-field scope
/// picker and the object/multiobject selectors.
///
/// The `id` is minted per-install (uuidv7), so it is NOT portable across
/// installs; `token` (`app_label.model`) is the stable cross-install handle.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ContentTypeResponse {
    /// Per-install id (uuidv7).
    pub id: Uuid,
    /// NetBox app label, e.g. `dcim`.
    pub app_label: String,
    /// NetBox model, e.g. `site`.
    pub model: String,
    /// Stable `app_label.model` token, e.g. `dcim.site`.
    pub token: String,
    /// Human-readable label, e.g. `Site (dcim)`.
    pub label: String,
    /// Whether this object type is fully wired into the typed custom-field
    /// read/write/reveal pipeline and can be selected as a field scope.
    pub supported_for_custom_fields: bool,
    /// Feature capabilities for models with a pinned native contract; absent
    /// for the rest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities:
        Option<piping_inventory_domain::inventory::domain::content_type::ModelCapabilities>,
}

/// Build a human label from `(app_label, model)`, e.g.
/// `("dcim", "virtualmachine")` → `"Virtualmachine (dcim)"`. Deterministic and
/// source-free so it stays install-portable.
fn content_type_label(app_label: &str, model: &str) -> String {
    let mut model_title = String::with_capacity(model.len());
    let mut chars = model.chars();
    if let Some(first) = chars.next() {
        model_title.extend(first.to_uppercase());
        model_title.extend(chars);
    }
    format!("{model_title} ({app_label})")
}

fn supports_custom_fields_scope(token: &str) -> bool {
    if let Some(definition) =
        piping_inventory_domain::inventory::domain::content_type::by_token(token)
        && let Some(capabilities) = definition.capabilities()
    {
        return capabilities.custom_fields;
    }
    matches!(
        token,
        CONTENT_TYPE_SITE
            | CONTENT_TYPE_DEVICE
            | "dcim.devicerole"
            | "dcim.devicetype"
            | CONTENT_TYPE_REGION
            | CONTENT_TYPE_CLUSTER
            | CONTENT_TYPE_TENANT
            | CONTENT_TYPE_VIRTUAL_MACHINE
            | CONTENT_TYPE_VIRTUAL_MACHINE_TYPE
            | CONTENT_TYPE_RACK_GROUP
            | CONTENT_TYPE_MODULE_BAY_TYPE
            | CONTENT_TYPE_MODULE_TYPE
            | CONTENT_TYPE_MODULE_TYPE_PROFILE
            | CONTENT_TYPE_CIRCUIT_GROUP_ASSIGNMENT
            | CONTENT_TYPE_VLAN_TRANSLATION_POLICY
            | CONTENT_TYPE_VLAN_TRANSLATION_RULE
            | CONTENT_TYPE_VIRTUAL_CIRCUIT_TERMINATION
            | CONTENT_TYPE_L2VPN
            | CONTENT_TYPE_L2VPN_TERMINATION
            | CONTENT_TYPE_CABLE_BUNDLE
            | CONTENT_TYPE_FHRP_GROUP
            | CONTENT_TYPE_WIRELESS_LAN_GROUP
            | CONTENT_TYPE_WIRELESS_LAN
            | CONTENT_TYPE_WIRELESS_LINK
    )
}

/// Cleartext of an entity's secret custom fields, returned by the reveal
/// endpoint after the per-entity `Action::Secret` check passes.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct CustomFieldRevealResponse {
    /// Per-object custom field `name -> value` map with secret values resolved
    /// to cleartext.
    // dynamic: per-object custom field name->value map (definition+value, secrets revealed)
    pub custom_fields: Value,
}

const fn default_true() -> bool {
    true
}

// ── Helpers ─────────────────────────────────────────────────────────────────

async fn ensure_access(
    state: &AppState,
    request_context: &RequestContext,
    action: Action,
) -> Result<(), AppError> {
    crate::api::permission_helpers::ensure_access(
        state,
        request_context,
        action,
        ResourceType::Inventory,
    )
    .await
}

fn parse_field_type(
    raw: &str,
) -> Result<piping_inventory_domain::custom_fields::CustomFieldType, AppError> {
    piping_inventory_domain::custom_fields::CustomFieldType::parse(raw)
        .ok_or_else(|| AppError::Validation(format!("unknown custom field type '{raw}'")))
}

fn parse_ui_visible(raw: &str) -> Result<UiVisible, AppError> {
    UiVisible::parse(raw).ok_or_else(|| AppError::Validation(format!("invalid ui_visible '{raw}'")))
}

fn parse_ui_editable(raw: &str) -> Result<UiEditable, AppError> {
    UiEditable::parse(raw)
        .ok_or_else(|| AppError::Validation(format!("invalid ui_editable '{raw}'")))
}

fn parse_filter_logic(raw: &str) -> Result<FilterLogic, AppError> {
    FilterLogic::parse(raw)
        .ok_or_else(|| AppError::Validation(format!("invalid filter_logic '{raw}'")))
}

fn build_definition_list_filter(
    query: &CustomFieldDefinitionListQuery,
) -> Result<CustomFieldDefinitionListFilter, AppError> {
    let field_type = parse_csv_strings(query.field_type.as_deref());
    for value in &field_type {
        parse_field_type(value)?;
    }
    let group_name = parse_csv_strings(query.group_name.as_deref());
    let ui_visible = parse_csv_strings(query.ui_visible.as_deref());
    for value in &ui_visible {
        parse_ui_visible(value)?;
    }
    let ui_editable = parse_csv_strings(query.ui_editable.as_deref());
    for value in &ui_editable {
        parse_ui_editable(value)?;
    }
    let filter_logic = parse_csv_strings(query.filter_logic.as_deref());
    for value in &filter_logic {
        parse_filter_logic(value)?;
    }

    Ok(CustomFieldDefinitionListFilter {
        excluded_ids: Vec::new(),
        applicability: None,
        search: query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        field_type,
        group_name,
        ui_visible,
        ui_editable,
        filter_logic,
        choice_set_id: parse_csv_uuids(query.choice_set_id.as_deref(), "choice_set_id")?,
        related_object_type_id: parse_csv_uuids(
            query.related_object_type_id.as_deref(),
            "related_object_type_id",
        )?,
        object_type_id: parse_csv_uuids(query.object_type_id.as_deref(), "object_type_id")?,
        sort: SortSpec::parse_columns(
            query.sort.as_deref(),
            query.order.as_deref(),
            CUSTOM_FIELD_DEFINITION_COLUMNS,
        )?,
    })
}

/// Definitions the caller cannot read because every host context they apply to
/// is outside the caller's Inventory grants.
///
/// This is the row mask of the catalog list, and portal search reuses it
/// verbatim: it is not a permission the collection-wide `READ INVENTORY` gate
/// lacks, and it never widens that gate. `pub(crate)` so the search provider can
/// call the same owner instead of copying the rule.
pub(crate) async fn inaccessible_host_definitions(
    state: &AppState,
    request_context: &RequestContext,
    requested_types: &[Uuid],
) -> Result<Vec<Uuid>, AppError> {
    // Unrestricted schema readers can define fields before creating any hosts.
    // Scoped readers must not use the admin catalog to bypass host metadata access.
    match resolve_host_custom_field_visibility(state, request_context).await {
        Ok(predicate) if predicate.is_always() => return Ok(Vec::new()),
        Ok(_) | Err(AppError::Validation(_)) => {}
        Err(error) => return Err(error),
    }
    let target_visibility = resolve_inventory_connection_target_visibility(state, request_context)
        .await?
        .into_filter();
    let mut protected = HashSet::new();
    let mut visible = HashSet::new();
    for (app, model, context) in [
        ("dcim", "device", CONTENT_TYPE_DEVICE),
        (
            "virtualization",
            "virtualmachine",
            CONTENT_TYPE_VIRTUAL_MACHINE,
        ),
    ] {
        let content_type = state
            .services
            .custom_field_definitions
            .resolve_content_type_id(app, model)
            .await?
            .ok_or_else(|| AppError::Validation("Unsupported host context".into()))?;
        if !requested_types.is_empty() && !requested_types.contains(&content_type) {
            continue;
        }
        protected.extend(
            definitions_for_context(state, context)
                .await?
                .into_iter()
                .map(|field| field.id),
        );
        let (fields, _) =
            inventory_host_fields(state, request_context, context, target_visibility.clone())
                .await?;
        visible.extend(fields.into_iter().map(|field| field.id));
    }
    let mut excluded: Vec<_> = protected.difference(&visible).copied().collect();
    excluded.sort_unstable();
    Ok(excluded)
}

// ── Definition endpoints ────────────────────────────────────────────────────

/// List custom-field definitions.
#[utoipa::path(
    get,
    path = "/api/v1/custom-fields",
    tag = "custom-fields",
    params(CustomFieldDefinitionListQuery),
    responses(
        (status = 200, description = "Custom field definitions", body = CustomFieldDefinitionListResponse),
        (status = "4XX", description = "Custom field list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Custom field list request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_custom_fields(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<CustomFieldDefinitionListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read).await {
        return handle_app_error(error);
    }
    let (limit, offset) = normalize_page(query.limit, query.offset);
    let mut filter = match build_definition_list_filter(&query) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    if let Some(raw) = query.subject.as_deref() {
        let (content_type_id, context) =
            match resolve_field_subject(&state, &request_context, raw).await {
                Ok(subject) => subject,
                Err(error) => return handle_app_error(error),
            };
        if !filter.object_type_id.is_empty() && !filter.object_type_id.contains(&content_type_id) {
            return handle_app_error(AppError::Validation(
                "Conflicting custom-field subject and object type".into(),
            ));
        }
        filter.object_type_id = vec![content_type_id];
        filter.applicability = Some(context);
    }
    filter.excluded_ids =
        match inaccessible_host_definitions(&state, &request_context, &filter.object_type_id).await
        {
            Ok(ids) => ids,
            Err(error) => return handle_app_error(error),
        };
    let items = match state
        .services
        .custom_field_definitions
        .list_page(&filter, limit, offset)
        .await
    {
        Ok(definitions) => definitions
            .into_iter()
            .map(CustomFieldDefinitionResponse::from)
            .collect(),
        Err(error) => return handle_app_error(error),
    };
    let total = match state.services.custom_field_definitions.count(&filter).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    (
        StatusCode::OK,
        Json(CustomFieldDefinitionListResponse {
            items,
            total,
            limit,
            offset,
        }),
    )
        .into_response()
}

/// Get a custom-field definition.
#[utoipa::path(
    get,
    path = "/api/v1/custom-fields/{id}",
    tag = "custom-fields",
    params(("id" = String, Path, description = "Custom field id")),
    responses(
        (status = 200, description = "Custom field definition", body = CustomFieldDefinitionResponse),
        (status = 404, description = "Custom field not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Custom field request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Custom field request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_custom_field(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read).await {
        return handle_app_error(error);
    }
    match inaccessible_host_definitions(&state, &request_context, &[]).await {
        Ok(ids) if ids.contains(&id) => {
            return handle_app_error(AppError::NotFound("Custom field not found".into()));
        }
        Ok(_) => {}
        Err(error) => return handle_app_error(error),
    }
    match state.services.custom_field_definitions.get(id).await {
        Ok(Some(def)) => (
            StatusCode::OK,
            Json(CustomFieldDefinitionResponse::from(def)),
        )
            .into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Custom field not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a custom-field definition.
#[utoipa::path(
    post,
    path = "/api/v1/custom-fields",
    tag = "custom-fields",
    request_body = CustomFieldDefinitionCreatePayload,
    responses(
        (status = 201, description = "Custom field created", body = CustomFieldDefinitionResponse),
        (status = "4XX", description = "Custom field create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Custom field create request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_custom_field(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<CustomFieldDefinitionCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Create).await {
        return handle_app_error(error);
    }
    let input = match build_new_definition(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state.services.custom_field_definitions.create(input).await {
        Ok(def) => (
            StatusCode::CREATED,
            Json(CustomFieldDefinitionResponse::from(def)),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a custom-field definition.
#[utoipa::path(
    patch,
    path = "/api/v1/custom-fields/{id}",
    tag = "custom-fields",
    params(("id" = String, Path, description = "Custom field id")),
    request_body = CustomFieldDefinitionUpdatePayload,
    responses(
        (status = 200, description = "Custom field updated", body = CustomFieldDefinitionResponse),
        (status = 404, description = "Custom field not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Custom field update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Custom field update request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_custom_field(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<CustomFieldDefinitionUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Update).await {
        return handle_app_error(error);
    }
    let input = match build_update_definition(payload) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    match state
        .services
        .custom_field_definitions
        .update(id, input)
        .await
    {
        Ok(Some(def)) => (
            StatusCode::OK,
            Json(CustomFieldDefinitionResponse::from(def)),
        )
            .into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Custom field not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a custom-field definition.
#[utoipa::path(
    delete,
    path = "/api/v1/custom-fields/{id}",
    tag = "custom-fields",
    params(("id" = String, Path, description = "Custom field id")),
    responses(
        (status = 204, description = "Custom field deleted"),
        (status = 404, description = "Custom field not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Custom field delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Custom field delete request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_custom_field(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Delete).await {
        return handle_app_error(error);
    }
    match state.services.custom_field_definitions.delete(id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => handle_app_error(AppError::NotFound("Custom field not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

// ── Choice-set endpoints ────────────────────────────────────────────────────

/// List custom-field choice sets.
#[utoipa::path(
    get,
    path = "/api/v1/custom-field-choice-sets",
    tag = "custom-fields",
    params(ChoiceSetListQuery),
    responses(
        (status = 200, description = "Custom field choice sets", body = ChoiceSetListResponse),
        (status = "4XX", description = "Choice set list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Choice set list request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_custom_field_choice_sets(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ChoiceSetListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read).await {
        return handle_app_error(error);
    }
    let (limit, offset) = normalize_page(query.limit, query.offset);
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CUSTOM_FIELD_CHOICE_SET_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let filter = CustomFieldChoiceSetListFilter {
        search: query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        sort,
    };
    let items = match state
        .services
        .custom_field_choice_sets
        .list_page(&filter, limit, offset)
        .await
    {
        Ok(sets) => sets.into_iter().map(ChoiceSetResponse::from).collect(),
        Err(error) => return handle_app_error(error),
    };
    let total = match state.services.custom_field_choice_sets.count(&filter).await {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    (
        StatusCode::OK,
        Json(ChoiceSetListResponse {
            items,
            total,
            limit,
            offset,
        }),
    )
        .into_response()
}

/// Get a custom-field choice set.
#[utoipa::path(
    get,
    path = "/api/v1/custom-field-choice-sets/{id}",
    tag = "custom-fields",
    params(("id" = String, Path, description = "Choice set id")),
    responses(
        (status = 200, description = "Custom field choice set", body = ChoiceSetResponse),
        (status = 404, description = "Choice set not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Choice set request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Choice set request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_custom_field_choice_set(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read).await {
        return handle_app_error(error);
    }
    match state.services.custom_field_choice_sets.get(id).await {
        Ok(Some(set)) => (StatusCode::OK, Json(ChoiceSetResponse::from(set))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Choice set not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Create a custom-field choice set.
#[utoipa::path(
    post,
    path = "/api/v1/custom-field-choice-sets",
    tag = "custom-fields",
    request_body = ChoiceSetCreatePayload,
    responses(
        (status = 201, description = "Choice set created", body = ChoiceSetResponse),
        (status = "4XX", description = "Choice set create request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Choice set create request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn create_custom_field_choice_set(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ChoiceSetCreatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Create).await {
        return handle_app_error(error);
    }
    let input = NewCustomFieldChoiceSet {
        name: payload.name,
        description: payload.description,
        extra_choices: payload
            .extra_choices
            .into_iter()
            .map(Choice::from)
            .collect(),
        order_alphabetically: payload.order_alphabetically,
        choice_colors: payload.choice_colors,
    };
    match state.services.custom_field_choice_sets.create(&input).await {
        Ok(set) => (StatusCode::CREATED, Json(ChoiceSetResponse::from(set))).into_response(),
        Err(error) => handle_app_error(error),
    }
}

/// Update a custom-field choice set.
#[utoipa::path(
    patch,
    path = "/api/v1/custom-field-choice-sets/{id}",
    tag = "custom-fields",
    params(("id" = String, Path, description = "Choice set id")),
    request_body = ChoiceSetUpdatePayload,
    responses(
        (status = 200, description = "Choice set updated", body = ChoiceSetResponse),
        (status = 404, description = "Choice set not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Choice set update request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Choice set update request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn update_custom_field_choice_set(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<ChoiceSetUpdatePayload>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Update).await {
        return handle_app_error(error);
    }
    let input = UpdateCustomFieldChoiceSet {
        name: payload.name,
        description: payload.description,
        extra_choices: payload
            .extra_choices
            .map(|choices| choices.into_iter().map(Choice::from).collect()),
        order_alphabetically: payload.order_alphabetically,
        choice_colors: payload.choice_colors,
    };
    match state
        .services
        .custom_field_choice_sets
        .update(id, &input)
        .await
    {
        Ok(Some(set)) => (StatusCode::OK, Json(ChoiceSetResponse::from(set))).into_response(),
        Ok(None) => handle_app_error(AppError::NotFound("Choice set not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

/// Delete a custom-field choice set.
#[utoipa::path(
    delete,
    path = "/api/v1/custom-field-choice-sets/{id}",
    tag = "custom-fields",
    params(("id" = String, Path, description = "Choice set id")),
    responses(
        (status = 204, description = "Choice set deleted"),
        (status = 404, description = "Choice set not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Choice set delete request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Choice set delete request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn delete_custom_field_choice_set(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Delete).await {
        return handle_app_error(error);
    }
    match state.services.custom_field_choice_sets.delete(id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => handle_app_error(AppError::NotFound("Choice set not found".to_string())),
        Err(error) => handle_app_error(error),
    }
}

// ── Content-type listing ─────────────────────────────────────────────────────

/// List the seeded inventory content types for the custom-field scope picker.
///
/// Content-type ids are minted per-install, so the picker reads them here
/// (labeled, with the install-portable `app_label.model` token) instead of
/// hardcoding uuids.
#[utoipa::path(
    get,
    path = "/api/v1/inventory/content-types",
    tag = "custom-fields",
    params(ContentTypeListQuery),
    responses(
        (status = 200, description = "Inventory content types", body = [ContentTypeResponse]),
        (status = "4XX", description = "Content type list request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Content type list request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn list_content_types(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<ContentTypeListQuery>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    if let Err(error) = ensure_access(&state, &request_context, Action::Read).await {
        return handle_app_error(error);
    }
    let sort = match SortSpec::parse_columns(
        query.sort.as_deref(),
        query.order.as_deref(),
        CONTENT_TYPE_COLUMNS,
    ) {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };
    let app_labels = parse_csv_strings(query.app_label.as_deref());
    let models = parse_csv_strings(query.model.as_deref());
    match state
        .services
        .custom_field_definitions
        .list_content_types(sort, &app_labels, &models)
        .await
    {
        Ok(rows) => {
            let items: Vec<ContentTypeResponse> = rows
                .into_iter()
                .map(|row| {
                    let label = content_type_label(&row.app_label, &row.model);
                    let token = format!("{}.{}", row.app_label, row.model);
                    ContentTypeResponse {
                        id: row.id,
                        app_label: row.app_label,
                        model: row.model,
                        supported_for_custom_fields: supports_custom_fields_scope(&token),
                        capabilities:
                            piping_inventory_domain::inventory::domain::content_type::by_token(
                                &token,
                            )
                            .and_then(|def| def.capabilities()),
                        token,
                        label,
                    }
                })
                .collect();
            (StatusCode::OK, Json(items)).into_response()
        }
        Err(error) => handle_app_error(error),
    }
}

// ── Per-entity secret reveal ─────────────────────────────────────────────────

/// Reveal the cleartext secret custom-field values of one inventory entity.
///
/// The `{entity}` path segment is one of `sites`, `devices`, `regions`,
/// `clusters`, `tenants`, `virtual-machines`, `virtual-machine-types`,
/// `rack-groups`, `cable-bundles`, `fhrp-groups`.
/// The reveal is gated per entity by the attribute-based
/// `Action::Secret` check against the fetched entity's attributes, and the
/// access is audit-logged.
#[utoipa::path(
    post,
    path = "/api/v1/inventory/{entity}/{id}/custom-fields/reveal",
    tag = "custom-fields",
    params(
        ("entity" = String, Path, description = "Entity kind: sites | site_types | devices | device_roles | device_types | regions | clusters | tenants | virtual-machines | virtual-machine-types | rack-groups | cable-bundles | fhrp-groups | wireless_lan_groups | wireless_lans | wireless_links"),
        ("id" = String, Path, description = "Entity id"),
    ),
    responses(
        (status = 200, description = "Revealed secret custom fields", body = CustomFieldRevealResponse),
        (status = 403, description = "Secret reveal denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 404, description = "Entity not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "4XX", description = "Reveal request was rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = "5XX", description = "Reveal request failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn reveal_entity_custom_fields(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Path((entity, id)): Path<(String, Uuid)>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, auth_context, &headers);
    let kind = match InventoryEntityKind::parse(&entity) {
        Some(kind) => kind,
        None => {
            return handle_app_error(AppError::NotFound(format!(
                "unknown inventory entity '{entity}'"
            )));
        }
    };

    let entity = async {
        // The canonical typed Inventory read boundary decides which row this
        // caller may read, before any custom-field value is returned: an
        // attribute-less coarse preflight is not enough, because a broad read
        // narrowed by a typed deny must still hide its row.
        let mut scope = EntityReadScope::resolve(&state, &request_context).await?;
        let predicate = scope.row_predicate(&state, &request_context, kind).await?;
        fetch_visible_entity_row(&state, kind, id, &predicate).await
    }
    .await;

    let (raw_custom_fields, attributes) = match entity {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    if let Err(error) = state
        .services
        .policy_evaluation
        .ensure_access_with_attributes(
            &request_context,
            Action::Secret,
            ResourceType::Inventory,
            Some(&format!("inventory:{id}")),
            attributes
                .as_object()
                .map(|attributes| attributes.clone().into_iter().collect()),
        )
        .await
    {
        return handle_app_error(error);
    }
    let actor_id = match request_context.require_authenticated_user_id() {
        Ok(user_id) => Some(user_id),
        Err(error) => return handle_app_error(error),
    };

    let view = match state
        .services
        .custom_field_values
        .reveal_for_entity_token(kind.content_type_token(), id, &raw_custom_fields)
        .await
    {
        Ok(view) => view,
        Err(error) => return handle_app_error(error),
    };

    let revealed_keys: Vec<String> = view
        .fields
        .iter()
        .filter(|field| field.is_secret)
        .map(|field| field.name.clone())
        .collect();
    let event = AuditEvent {
        id: Uuid::now_v7(),
        event_type: "inventory.custom_fields.reveal".to_string(),
        actor_id,
        actor_kind: request_context.audit_actor_kind().to_string(),
        target_type: Some(format!("inventory:{}", kind.content_type_token())),
        target_id: Some(id),
        metadata: serde_json::json!({ "keys": revealed_keys }),
        created_at: Utc::now(),
    };
    let event = match event.with_context(AuditContext::api(
        AuditOutcome::Succeeded,
        Some(&request_context.correlation_id),
    )) {
        Ok(event) => event,
        Err(error) => return handle_app_error(error),
    };
    if let Err(error) = state.services.audit.record_event(event).await {
        return handle_app_error(error);
    }

    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(CustomFieldRevealResponse {
            custom_fields: view.to_value_map(),
        }),
    )
        .into_response()
}

/// One policy attribute the `Secret` gate receives for a custom-field entity.
enum SecretAttribute {
    /// A stored row column, read as JSON exactly as the enforcement site passed it.
    Column(&'static str),
    /// The row's own id, exposed under the policy key the base projection used.
    RowId,
    /// The canonical content-type token of a stored reference column.
    ContentTypeToken(&'static str),
}

/// The explicit, closed-world `Secret` attribute projection of one content type.
///
/// This table is the whole attribute contract of the per-entity secret gate: the
/// keys the base per-kind projection supplied (so a stored deny or allow keeps
/// every component it matched), plus the canonical `object_type` added by the
/// query. Column names and content-type tokens are static table/registry facts,
/// every value is read from the persisted row, and `custom_field_data` and
/// credential columns are never projected. A projected column the table does not
/// have fails the read closed (see `fetch_visible_entity_row`) instead of
/// dropping the attribute and silently weakening a stored deny.
fn secret_attribute_projection(token: &str) -> &'static [(&'static str, SecretAttribute)] {
    match token {
        "dcim.devicerole" => &[("name", SecretAttribute::Column("name"))],
        "dcim.devicetype" => &[
            ("model", SecretAttribute::Column("model")),
            (
                "manufacturer_id",
                SecretAttribute::Column("manufacturer_id"),
            ),
        ],
        "dcim.sitetype" => &[("name", SecretAttribute::Column("name"))],
        "wireless.wirelesslangroup" => &[
            ("owner_id", SecretAttribute::Column("owner_id")),
            ("parent_id", SecretAttribute::Column("parent_id")),
        ],
        "wireless.wirelesslan" => &[
            ("owner_id", SecretAttribute::Column("owner_id")),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("status", SecretAttribute::Column("status")),
            ("group_id", SecretAttribute::Column("group_id")),
            ("scope_id", SecretAttribute::Column("scope_id")),
            (
                "scope_type",
                SecretAttribute::ContentTypeToken("scope_type_id"),
            ),
        ],
        "wireless.wirelesslink" => &[
            ("owner_id", SecretAttribute::Column("owner_id")),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("status", SecretAttribute::Column("status")),
            ("interface_a_id", SecretAttribute::Column("interface_a_id")),
            ("interface_b_id", SecretAttribute::Column("interface_b_id")),
        ],
        "dcim.modulebaytype" => &[
            ("owner_id", SecretAttribute::Column("owner_id")),
            (
                "manufacturer_id",
                SecretAttribute::Column("manufacturer_id"),
            ),
        ],
        "dcim.moduletype" => &[
            ("owner_id", SecretAttribute::Column("owner_id")),
            (
                "manufacturer_id",
                SecretAttribute::Column("manufacturer_id"),
            ),
            ("profile_id", SecretAttribute::Column("profile_id")),
        ],
        "dcim.moduletypeprofile" => &[("owner_id", SecretAttribute::Column("owner_id"))],
        "circuits.virtualcircuittermination" => &[
            (
                "virtual_circuit_id",
                SecretAttribute::Column("virtual_circuit_id"),
            ),
            ("interface_id", SecretAttribute::Column("interface_id")),
            ("role", SecretAttribute::Column("role")),
        ],
        "vpn.l2vpn" => &[
            ("owner_id", SecretAttribute::Column("owner_id")),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("type", SecretAttribute::Column("type")),
            ("status", SecretAttribute::Column("status")),
        ],
        "vpn.l2vpntermination" => &[
            ("l2vpn_id", SecretAttribute::Column("l2vpn_id")),
            (
                "assigned_object_type",
                SecretAttribute::ContentTypeToken("assigned_object_type_id"),
            ),
            (
                "assigned_object_id",
                SecretAttribute::Column("assigned_object_id"),
            ),
        ],
        "ipam.vlantranslationpolicy" => &[("owner_id", SecretAttribute::Column("owner_id"))],
        "ipam.vlantranslationrule" => &[("policy_id", SecretAttribute::Column("policy_id"))],
        "circuits.circuitgroupassignment" => &[
            ("group_id", SecretAttribute::Column("group_id")),
            (
                "member_type",
                SecretAttribute::ContentTypeToken("member_type_id"),
            ),
            ("member_id", SecretAttribute::Column("member_id")),
        ],
        "dcim.rackgroup" => &[("owner_id", SecretAttribute::Column("owner_id"))],
        "dcim.cablebundle" => &[("owner_id", SecretAttribute::Column("owner_id"))],
        "ipam.fhrpgroup" => &[("protocol", SecretAttribute::Column("protocol"))],
        // A virtual-machine type is a global reference object: its documented
        // secret contract scopes on the stored default platform.
        "virtualization.virtualmachinetype" => &[(
            "platform_id",
            SecretAttribute::Column("default_platform_id"),
        )],
        "dcim.site" => &[
            ("site_id", SecretAttribute::RowId),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("status", SecretAttribute::Column("status")),
        ],
        "dcim.device" => &[
            ("site_id", SecretAttribute::Column("site_id")),
            ("role_id", SecretAttribute::Column("role_id")),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("status", SecretAttribute::Column("status")),
        ],
        "dcim.region" => &[("region_id", SecretAttribute::RowId)],
        "virtualization.cluster" => &[
            ("site_id", SecretAttribute::Column("_site_id")),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("status", SecretAttribute::Column("status")),
        ],
        "tenancy.tenant" => &[("tenant_id", SecretAttribute::RowId)],
        "virtualization.virtualmachine" => &[
            ("site_id", SecretAttribute::Column("site_id")),
            ("role_id", SecretAttribute::Column("role_id")),
            ("tenant_id", SecretAttribute::Column("tenant_id")),
            ("status", SecretAttribute::Column("status")),
        ],
        _ => &[],
    }
}

/// The cooling record types whose base projection passed the stored row itself.
/// The projection keeps that fidelity while never carrying the raw custom-field
/// blob or any credential column.
fn is_cooling_content_type(token: &str) -> bool {
    matches!(
        token,
        "dcim.coolingsource" | "dcim.coolingfeed" | "dcim.coolingintake" | "dcim.coolingoutflow"
    )
}

/// Stored custom-field data and the policy attribute object of ONE row the
/// caller's typed Inventory read admits.
///
/// This is the single fetch/projection owner for per-entity custom fields. The
/// table comes from the canonical content-type registry, the caller's typed read
/// predicate is applied to the row itself before any value is returned (so a
/// broad read narrowed by a typed deny hides the row exactly as the native
/// collections do), and the attributes are that type's explicit
/// `secret_attribute_projection` read from the same persisted row. A hidden row
/// is reported exactly like a missing one, and a projected column the table does
/// not have makes the read fail closed.
async fn fetch_visible_entity_row(
    state: &AppState,
    kind: InventoryEntityKind,
    id: Uuid,
    predicate: &VisibilityPredicate,
) -> Result<(Value, Value), AppError> {
    let token = kind.content_type_token();
    let definition = content_type::by_token(token).ok_or_else(|| {
        AppError::Internal(format!(
            "Custom-field entity type {token} is not registered"
        ))
    })?;
    let mut query = QueryBuilder::<Postgres>::new(
        "SELECT t.custom_field_data AS custom_field_data, \
         jsonb_build_object('object_type', ",
    );
    query.push_bind(token.to_owned());
    query.push(")");
    let mut projected_columns: Vec<&'static str> = Vec::new();
    for (key, attribute) in secret_attribute_projection(token) {
        query
            .push(" || jsonb_build_object(")
            .push_bind((*key).to_owned())
            .push(", ");
        match attribute {
            SecretAttribute::Column(column) => {
                query
                    .push("to_jsonb(t) -> ")
                    .push_bind((*column).to_owned());
                projected_columns.push(*column);
            }
            SecretAttribute::RowId => {
                query.push("to_jsonb(t) -> 'id'");
            }
            SecretAttribute::ContentTypeToken(column) => {
                query
                    .push(
                        "(SELECT content_type.app_label || '.' || content_type.model \
                         FROM inventory_content_type content_type WHERE content_type.id = t.",
                    )
                    .push(*column)
                    .push(")");
                projected_columns.push(*column);
            }
        }
        query.push(")");
    }
    if is_cooling_content_type(token) {
        // The base projection handed the cooling record over as a whole; keep
        // every stored column except the raw custom-field blob.
        query
            .push(" || (to_jsonb(t) - ")
            .push_bind(vec!["custom_field_data".to_owned()])
            .push("::text[])");
    }
    query.push(" AS attributes FROM ");
    query.push(definition.table);
    query.push(" t WHERE t.id = ");
    query.push_bind(id);
    query.push(" AND ");
    push_visibility_expr(
        &mut query,
        predicate,
        &object_ref_visibility_columns(definition),
    );
    for column in projected_columns {
        // Fail closed when a projected column is missing from the table: an
        // absent attribute would silently stop a stored deny from firing.
        query
            .push(" AND to_jsonb(t) ? ")
            .push_bind(column.to_owned());
    }
    let row = query
        .build()
        .fetch_optional(&state.db_pool)
        .await
        .map_err(|error| {
            AppError::Database(format!("Failed to read custom-field entity: {error}"))
        })?;
    let Some(row) = row else {
        return Err(AppError::NotFound("Entity not found".into()));
    };
    Ok((
        row.try_get("custom_field_data")?,
        row.try_get("attributes")?,
    ))
}

/// The inventory entity kinds that carry per-entity custom fields, with their
/// NetBox content-type token.
#[derive(Debug, Clone, Copy)]
enum InventoryEntityKind {
    Cooling(piping_inventory_domain::inventory::domain::dcim::cooling::CoolingKind),
    Site,
    SiteType,
    Device,
    DeviceRole,
    DeviceType,
    Region,
    Cluster,
    Tenant,
    VirtualMachine,
    VirtualMachineType,
    RackGroup,
    ModuleBayType,
    ModuleType,
    ModuleTypeProfile,
    CircuitGroupAssignment,
    VlanTranslationPolicy,
    VlanTranslationRule,
    VirtualCircuitTermination,
    L2Vpn,
    L2VpnTermination,
    CableBundle,
    FhrpGroup,
    WirelessLanGroup,
    WirelessLan,
    WirelessLink,
}

impl InventoryEntityKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "cooling-sources" => Some(Self::Cooling(
                piping_inventory_domain::inventory::domain::dcim::cooling::CoolingKind::Source,
            )),
            "cooling-feeds" => Some(Self::Cooling(
                piping_inventory_domain::inventory::domain::dcim::cooling::CoolingKind::Feed,
            )),
            "cooling-intakes" => Some(Self::Cooling(
                piping_inventory_domain::inventory::domain::dcim::cooling::CoolingKind::Intake,
            )),
            "cooling-outflows" => Some(Self::Cooling(
                piping_inventory_domain::inventory::domain::dcim::cooling::CoolingKind::Outflow,
            )),
            "sites" => Some(Self::Site),
            "site_types" => Some(Self::SiteType),
            "devices" => Some(Self::Device),
            "device_roles" => Some(Self::DeviceRole),
            "device_types" => Some(Self::DeviceType),
            "regions" => Some(Self::Region),
            "clusters" => Some(Self::Cluster),
            "tenants" => Some(Self::Tenant),
            "virtual-machines" => Some(Self::VirtualMachine),
            "virtual-machine-types" => Some(Self::VirtualMachineType),
            "rack-groups" => Some(Self::RackGroup),
            "module-bay-types" => Some(Self::ModuleBayType),
            "module-types" => Some(Self::ModuleType),
            "module-type-profiles" => Some(Self::ModuleTypeProfile),
            "circuit-group-assignments" => Some(Self::CircuitGroupAssignment),
            "vlan-translation-policies" => Some(Self::VlanTranslationPolicy),
            "vlan-translation-rules" => Some(Self::VlanTranslationRule),
            "virtual-circuit-terminations" => Some(Self::VirtualCircuitTermination),
            "l2vpns" => Some(Self::L2Vpn),
            "l2vpn-terminations" => Some(Self::L2VpnTermination),
            "cable-bundles" => Some(Self::CableBundle),
            "fhrp-groups" => Some(Self::FhrpGroup),
            "wireless_lan_groups" => Some(Self::WirelessLanGroup),
            "wireless_lans" => Some(Self::WirelessLan),
            "wireless_links" => Some(Self::WirelessLink),
            _ => None,
        }
    }

    fn content_type_token(self) -> &'static str {
        match self {
            Self::Cooling(kind) => kind.content_type(),
            Self::Site => CONTENT_TYPE_SITE,
            Self::SiteType => "dcim.sitetype",
            Self::Device => CONTENT_TYPE_DEVICE,
            Self::DeviceRole => "dcim.devicerole",
            Self::DeviceType => "dcim.devicetype",
            Self::Region => CONTENT_TYPE_REGION,
            Self::Cluster => CONTENT_TYPE_CLUSTER,
            Self::Tenant => CONTENT_TYPE_TENANT,
            Self::VirtualMachine => CONTENT_TYPE_VIRTUAL_MACHINE,
            Self::VirtualMachineType => CONTENT_TYPE_VIRTUAL_MACHINE_TYPE,
            Self::RackGroup => CONTENT_TYPE_RACK_GROUP,
            Self::ModuleBayType => CONTENT_TYPE_MODULE_BAY_TYPE,
            Self::ModuleType => CONTENT_TYPE_MODULE_TYPE,
            Self::ModuleTypeProfile => CONTENT_TYPE_MODULE_TYPE_PROFILE,
            Self::CircuitGroupAssignment => CONTENT_TYPE_CIRCUIT_GROUP_ASSIGNMENT,
            Self::VlanTranslationPolicy => CONTENT_TYPE_VLAN_TRANSLATION_POLICY,
            Self::VlanTranslationRule => CONTENT_TYPE_VLAN_TRANSLATION_RULE,
            Self::VirtualCircuitTermination => CONTENT_TYPE_VIRTUAL_CIRCUIT_TERMINATION,
            Self::L2Vpn => CONTENT_TYPE_L2VPN,
            Self::L2VpnTermination => CONTENT_TYPE_L2VPN_TERMINATION,
            Self::CableBundle => CONTENT_TYPE_CABLE_BUNDLE,
            Self::FhrpGroup => CONTENT_TYPE_FHRP_GROUP,
            Self::WirelessLanGroup => CONTENT_TYPE_WIRELESS_LAN_GROUP,
            Self::WirelessLan => CONTENT_TYPE_WIRELESS_LAN,
            Self::WirelessLink => CONTENT_TYPE_WIRELESS_LINK,
        }
    }
}

pub const CONTENT_TYPE_SITE: &str = "dcim.site";
pub const CONTENT_TYPE_VIRTUAL_CIRCUIT_TERMINATION: &str =
    piping_inventory_domain::inventory::domain::circuits::virtual_circuit_termination::CONTENT_TYPE;
pub const CONTENT_TYPE_L2VPN: &str =
    piping_inventory_domain::inventory::domain::vpn::l2vpn::CONTENT_TYPE;
pub const CONTENT_TYPE_L2VPN_TERMINATION: &str =
    piping_inventory_domain::inventory::domain::vpn::l2vpn_termination::CONTENT_TYPE;
pub const CONTENT_TYPE_VLAN_TRANSLATION_POLICY: &str =
    piping_inventory_domain::inventory::domain::ipam::vlan_translation_policy::CONTENT_TYPE;
pub const CONTENT_TYPE_VLAN_TRANSLATION_RULE: &str =
    piping_inventory_domain::inventory::domain::ipam::vlan_translation_rule::CONTENT_TYPE;
pub const CONTENT_TYPE_DEVICE: &str = "dcim.device";
pub const CONTENT_TYPE_REGION: &str = "dcim.region";
pub const CONTENT_TYPE_CLUSTER: &str = "virtualization.cluster";
pub const CONTENT_TYPE_TENANT: &str = "tenancy.tenant";
pub const CONTENT_TYPE_VIRTUAL_MACHINE: &str = "virtualization.virtualmachine";
pub const CONTENT_TYPE_VIRTUAL_MACHINE_TYPE: &str = "virtualization.virtualmachinetype";
pub const CONTENT_TYPE_RACK_GROUP: &str = "dcim.rackgroup";
pub const CONTENT_TYPE_MODULE_BAY_TYPE: &str = "dcim.modulebaytype";
pub const CONTENT_TYPE_MODULE_TYPE: &str = "dcim.moduletype";
pub const CONTENT_TYPE_MODULE_TYPE_PROFILE: &str = "dcim.moduletypeprofile";
pub const CONTENT_TYPE_CIRCUIT_GROUP_ASSIGNMENT: &str =
    piping_inventory_domain::inventory::domain::circuits::circuit_group_assignment::CONTENT_TYPE;
pub const CONTENT_TYPE_CABLE_BUNDLE: &str = "dcim.cablebundle";
pub const CONTENT_TYPE_FHRP_GROUP: &str = "ipam.fhrpgroup";
pub const CONTENT_TYPE_WIRELESS_LAN_GROUP: &str = "wireless.wirelesslangroup";
pub const CONTENT_TYPE_WIRELESS_LAN: &str = "wireless.wirelesslan";
pub const CONTENT_TYPE_WIRELESS_LINK: &str = "wireless.wirelesslink";

// ── Payload → domain ────────────────────────────────────────────────────────

fn build_new_definition(
    payload: CustomFieldDefinitionCreatePayload,
) -> Result<NewCustomFieldDefinition, AppError> {
    let field_type = parse_field_type(&payload.field_type)?;
    let ui_visible = match payload.ui_visible.as_deref() {
        Some(raw) => parse_ui_visible(raw)?,
        None => UiVisible::Always,
    };
    let ui_editable = match payload.ui_editable.as_deref() {
        Some(raw) => parse_ui_editable(raw)?,
        None => UiEditable::Yes,
    };
    let filter_logic = match payload.filter_logic.as_deref() {
        Some(raw) => parse_filter_logic(raw)?,
        None => FilterLogic::Loose,
    };
    Ok(NewCustomFieldDefinition {
        name: payload.name,
        label: payload.label,
        field_type,
        description: payload.description,
        group_name: payload.group_name,
        required: payload.required,
        enforce_unique: payload.enforce_unique,
        is_secret: payload.is_secret,
        default_value: payload.default_value,
        weight: payload.weight,
        validation_minimum: payload.validation_minimum,
        validation_maximum: payload.validation_maximum,
        validation_regex: payload.validation_regex,
        validation_schema: payload.validation_schema,
        choice_set_id: payload.choice_set_id,
        related_object_type_id: payload.related_object_type_id,
        related_object_filter: payload.related_object_filter,
        ui_visible,
        ui_editable,
        is_cloneable: payload.is_cloneable,
        search_weight: payload.search_weight,
        filter_logic,
        object_types: payload.object_types,
        applicability: payload.applicability,
    })
}

fn build_update_definition(
    payload: CustomFieldDefinitionUpdatePayload,
) -> Result<UpdateCustomFieldDefinition, AppError> {
    let field_type = match payload.field_type.as_deref() {
        Some(raw) => Some(parse_field_type(raw)?),
        None => None,
    };
    let ui_visible = match payload.ui_visible.as_deref() {
        Some(raw) => Some(parse_ui_visible(raw)?),
        None => None,
    };
    let ui_editable = match payload.ui_editable.as_deref() {
        Some(raw) => Some(parse_ui_editable(raw)?),
        None => None,
    };
    let filter_logic = match payload.filter_logic.as_deref() {
        Some(raw) => Some(parse_filter_logic(raw)?),
        None => None,
    };
    Ok(UpdateCustomFieldDefinition {
        label: payload.label,
        field_type,
        description: payload.description,
        group_name: payload.group_name,
        required: payload.required,
        enforce_unique: payload.enforce_unique,
        is_secret: payload.is_secret,
        default_value: payload.default_value,
        weight: payload.weight,
        validation_minimum: payload.validation_minimum,
        validation_maximum: payload.validation_maximum,
        validation_regex: payload.validation_regex,
        validation_schema: payload.validation_schema,
        choice_set_id: payload.choice_set_id,
        related_object_type_id: payload.related_object_type_id,
        related_object_filter: payload.related_object_filter,
        ui_visible,
        ui_editable,
        is_cloneable: payload.is_cloneable,
        search_weight: payload.search_weight,
        filter_logic,
        object_types: payload.object_types,
        applicability: payload.applicability,
    })
}
