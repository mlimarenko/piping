//! Typed inventory bulk patch (`PIP-380`, `PIP-381`) and CSV/YAML preflight +
//! guarded apply (`PIP-383`, `PIP-382`) routes.
//!
//! Covers `devices`, `sites`, and `virtual_machines` with:
//! - Canonical capability registry (explicitly excluding unsupported entities/fields)
//! - Tri-state field patches (`keep` / `set` / `clear`) + CAS (`expected_updated_at`)
//! - Custom field validation + secret mask rejection
//! - Persisted per-item operation receipts, idempotency keys, and cancellation
//! - Bounded CSV/YAML parsers with unsafe-tag & alias-bomb rejection, zero-write
//!   preflight, immutable file/schema/plan digests, and transactional batch apply.

use std::collections::{HashMap, HashSet};

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::api::middleware::auth::AuthContext;
use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::permission_helpers::ensure_access;
use crate::api::rest::envelope_extractors::{EnvelopeJson, Path, RequireAuthenticated};
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::shared::json_schema::validate_against_schema;

const MAX_BULK_TARGETS: usize = 500;
const MAX_IMPORT_BYTES: usize = 5 * 1024 * 1024;
const MAX_IMPORT_ROWS: usize = 2_000;
const MAX_YAML_ALIASES: usize = 32;
const DEFAULT_BATCH_SIZE: usize = 50;
const MAX_BATCH_SIZE: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BulkEntitySpec {
    entity_type: &'static str,
    table: &'static str,
    content_type_token: &'static str,
    fields: &'static [BulkFieldSpec],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BulkFieldSpec {
    name: &'static str,
    column: &'static str,
    kind: BulkFieldKind,
    nullable: bool,
    allowed_values: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkFieldKind {
    Text,
    UuidRef,
    Enum,
}

const DEVICE_STATUSES: &[&str] = &[
    "offline",
    "active",
    "planned",
    "staged",
    "failed",
    "inventory",
    "decommissioning",
];
const SITE_STATUSES: &[&str] = &[
    "planned",
    "staging",
    "active",
    "decommissioning",
    "retired",
];
const VM_STATUSES: &[&str] = &[
    "offline",
    "active",
    "planned",
    "staged",
    "failed",
    "decommissioning",
];

const DEVICE_FIELDS: &[BulkFieldSpec] = &[
    BulkFieldSpec { name: "status", column: "status", kind: BulkFieldKind::Enum, nullable: false, allowed_values: DEVICE_STATUSES },
    BulkFieldSpec { name: "site_id", column: "site_id", kind: BulkFieldKind::UuidRef, nullable: false, allowed_values: &[] },
    BulkFieldSpec { name: "role_id", column: "role_id", kind: BulkFieldKind::UuidRef, nullable: false, allowed_values: &[] },
    BulkFieldSpec { name: "device_type_id", column: "device_type_id", kind: BulkFieldKind::UuidRef, nullable: false, allowed_values: &[] },
    BulkFieldSpec { name: "tenant_id", column: "tenant_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "platform_id", column: "platform_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "cluster_id", column: "cluster_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "description", column: "description", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "comments", column: "comments", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
];

const SITE_FIELDS: &[BulkFieldSpec] = &[
    BulkFieldSpec { name: "status", column: "status", kind: BulkFieldKind::Enum, nullable: false, allowed_values: SITE_STATUSES },
    BulkFieldSpec { name: "tenant_id", column: "tenant_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "region_id", column: "region_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "group_id", column: "group_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "facility", column: "facility", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "description", column: "description", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "comments", column: "comments", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
];

const VM_FIELDS: &[BulkFieldSpec] = &[
    BulkFieldSpec { name: "status", column: "status", kind: BulkFieldKind::Enum, nullable: false, allowed_values: VM_STATUSES },
    BulkFieldSpec { name: "site_id", column: "site_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "cluster_id", column: "cluster_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "role_id", column: "role_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "tenant_id", column: "tenant_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "platform_id", column: "platform_id", kind: BulkFieldKind::UuidRef, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "description", column: "description", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
    BulkFieldSpec { name: "comments", column: "comments", kind: BulkFieldKind::Text, nullable: true, allowed_values: &[] },
];

const BULK_ENTITIES: &[BulkEntitySpec] = &[
    BulkEntitySpec {
        entity_type: "devices",
        table: "dcim_device",
        content_type_token: "dcim.device",
        fields: DEVICE_FIELDS,
    },
    BulkEntitySpec {
        entity_type: "sites",
        table: "dcim_site",
        content_type_token: "dcim.site",
        fields: SITE_FIELDS,
    },
    BulkEntitySpec {
        entity_type: "virtual_machines",
        table: "virtualization_virtualmachine",
        content_type_token: "virtualization.virtualmachine",
        fields: VM_FIELDS,
    },
];

fn lookup_entity_spec(entity_type: &str) -> Result<&'static BulkEntitySpec, AppError> {
    BULK_ENTITIES
        .iter()
        .find(|spec| spec.entity_type == entity_type)
        .ok_or_else(|| {
            AppError::Validation(format!(
                "Entity type '{entity_type}' is not supported for typed bulk operations (supported: devices, sites, virtual_machines)"
            ))
        })
}

fn caller_label(auth: &AuthContext) -> String {
    auth.user_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "system".to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn is_secret_mask_sentinel(value: &Value) -> bool {
    match value.as_str() {
        Some(s) => {
            let trimmed = s.trim();
            trimmed == "••••••••" || trimmed == "********" || trimmed == "***" || trimmed == "[REDACTED]"
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// DTOs: Capabilities & Typed Bulk Patch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BulkFieldCapability {
    pub name: String,
    pub kind: String,
    pub nullable: bool,
    pub allowed_values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BulkEntityCapability {
    pub entity_type: String,
    pub content_type: String,
    pub supports_custom_fields: bool,
    pub supports_cas: bool,
    pub max_targets: usize,
    pub fields: Vec<BulkFieldCapability>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BulkCapabilitiesResponse {
    pub entities: Vec<BulkEntityCapability>,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BulkPatchOp {
    Keep,
    Set,
    Clear,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct BulkFieldPatch {
    pub op: BulkPatchOp,
    #[serde(default)]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct BulkPatchTarget {
    pub id: Uuid,
    #[serde(default)]
    pub expected_updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct TypedBulkPatchRequest {
    pub entity_type: String,
    pub targets: Vec<BulkPatchTarget>,
    #[serde(default)]
    pub patch: HashMap<String, BulkFieldPatch>,
    #[serde(default)]
    pub custom_fields: HashMap<String, BulkFieldPatch>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BulkOperationItemResponse {
    pub item_index: i32,
    pub object_id: Uuid,
    pub object_name: Option<String>,
    pub status: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub before_snapshot: Option<Value>,
    pub after_snapshot: Option<Value>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct BulkOperationReceiptResponse {
    pub id: Uuid,
    pub idempotency_key: Option<String>,
    pub entity_type: String,
    pub status: String,
    pub dry_run: bool,
    pub total_items: i32,
    pub committed_count: i32,
    pub failed_count: i32,
    pub cancelled_count: i32,
    pub cancel_requested: bool,
    pub patch_summary: Value,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub items: Vec<BulkOperationItemResponse>,
}

/// Validates a typed bulk patch payload against the canonical field registry.
pub fn validate_typed_bulk_patch(
    entity_type: &str,
    patch: &HashMap<String, BulkFieldPatch>,
    custom_fields: &HashMap<String, BulkFieldPatch>,
) -> Result<&'static BulkEntitySpec, AppError> {
    let spec = lookup_entity_spec(entity_type)?;
    if patch.is_empty() && custom_fields.is_empty() {
        return Err(AppError::Validation(
            "At least one field or custom_field patch entry is required".to_string(),
        ));
    }
    for (field_name, field_patch) in patch {
        let Some(field_spec) = spec.fields.iter().find(|f| f.name == field_name) else {
            return Err(AppError::Validation(format!(
                "Field '{field_name}' is forbidden or unsupported for bulk patch on '{entity_type}'"
            )));
        };
        match field_patch.op {
            BulkPatchOp::Keep => {}
            BulkPatchOp::Clear => {
                if !field_spec.nullable {
                    return Err(AppError::Validation(format!(
                        "Field '{field_name}' is required and cannot be cleared"
                    )));
                }
            }
            BulkPatchOp::Set => {
                let value = field_patch.value.as_ref().ok_or_else(|| {
                    AppError::Validation(format!(
                        "Field '{field_name}' with op='set' requires a non-null value"
                    ))
                })?;
                if value.is_null() {
                    return Err(AppError::Validation(format!(
                        "Field '{field_name}' with op='set' must not use null (use op='clear' instead)"
                    )));
                }
                match field_spec.kind {
                    BulkFieldKind::Enum => {
                        let s = value.as_str().ok_or_else(|| {
                            AppError::Validation(format!("Field '{field_name}' must be a string"))
                        })?;
                        if !field_spec.allowed_values.contains(&s) {
                            return Err(AppError::Validation(format!(
                                "Invalid value '{s}' for '{field_name}'"
                            )));
                        }
                    }
                    BulkFieldKind::UuidRef => {
                        let s = value.as_str().ok_or_else(|| {
                            AppError::Validation(format!("Field '{field_name}' must be a UUID string"))
                        })?;
                        Uuid::parse_str(s).map_err(|_| {
                            AppError::Validation(format!("Field '{field_name}' is not a valid UUID"))
                        })?;
                    }
                    BulkFieldKind::Text => {
                        if !value.is_string() {
                            return Err(AppError::Validation(format!(
                                "Field '{field_name}' must be a string"
                            )));
                        }
                    }
                }
            }
        }
    }

    for (cf_name, cf_patch) in custom_fields {
        if cf_name.trim().is_empty() {
            return Err(AppError::Validation(
                "Custom field key must not be empty".to_string(),
            ));
        }
        if cf_patch.op == BulkPatchOp::Set {
            let value = cf_patch.value.as_ref().ok_or_else(|| {
                AppError::Validation(format!(
                    "Custom field '{cf_name}' with op='set' requires a value"
                ))
            })?;
            if is_secret_mask_sentinel(value) {
                return Err(AppError::Validation(format!(
                    "Custom field '{cf_name}' cannot be written with a masked secret placeholder"
                )));
            }
        }
    }
    Ok(spec)
}

#[utoipa::path(
    get,
    path = "/api/v1/inventory/bulk-mutations/capabilities",
    tag = "inventory",
    responses(
        (status = 200, description = "Canonical bulk mutation capabilities", body = BulkCapabilitiesResponse),
    ),
)]
pub async fn get_bulk_capabilities(
    RequireAuthenticated(_auth): RequireAuthenticated,
) -> impl IntoResponse {
    let entities = BULK_ENTITIES
        .iter()
        .map(|spec| BulkEntityCapability {
            entity_type: spec.entity_type.to_string(),
            content_type: spec.content_type_token.to_string(),
            supports_custom_fields: true,
            supports_cas: true,
            max_targets: MAX_BULK_TARGETS,
            fields: spec
                .fields
                .iter()
                .map(|f| BulkFieldCapability {
                    name: f.name.to_string(),
                    kind: match f.kind {
                        BulkFieldKind::Text => "text",
                        BulkFieldKind::UuidRef => "uuid_ref",
                        BulkFieldKind::Enum => "enum",
                    }
                    .to_string(),
                    nullable: f.nullable,
                    allowed_values: f.allowed_values.iter().map(|v| (*v).to_string()).collect(),
                })
                .collect(),
        })
        .collect();
    (StatusCode::OK, Json(BulkCapabilitiesResponse { entities })).into_response()
}

async fn load_bulk_receipt(
    pool: &sqlx::PgPool,
    op_id: Uuid,
) -> Result<BulkOperationReceiptResponse, AppError> {
    let row = sqlx::query(
        "SELECT id, idempotency_key, entity_type, status, total_items, committed_count, failed_count, cancelled_count, cancel_requested, patch_summary, created_at, finished_at
         FROM inventory_bulk_operation
         WHERE id = $1",
    )
    .bind(op_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Bulk operation '{op_id}' not found")))?;

    let item_rows = sqlx::query(
        "SELECT item_index, object_id, object_name, status, error_code, error_message, before_snapshot, after_snapshot
         FROM inventory_bulk_operation_item
         WHERE operation_id = $1
         ORDER BY item_index ASC",
    )
    .bind(op_id)
    .fetch_all(pool)
    .await?;

    let items = item_rows
        .into_iter()
        .map(|r| BulkOperationItemResponse {
            item_index: r.get("item_index"),
            object_id: r.get("object_id"),
            object_name: r.get("object_name"),
            status: r.get("status"),
            error_code: r.get("error_code"),
            error_message: r.get("error_message"),
            before_snapshot: r.get("before_snapshot"),
            after_snapshot: r.get("after_snapshot"),
        })
        .collect();

    Ok(BulkOperationReceiptResponse {
        id: row.get("id"),
        idempotency_key: row.get("idempotency_key"),
        entity_type: row.get("entity_type"),
        status: row.get("status"),
        dry_run: false,
        total_items: row.get("total_items"),
        committed_count: row.get("committed_count"),
        failed_count: row.get("failed_count"),
        cancelled_count: row.get("cancelled_count"),
        cancel_requested: row.get("cancel_requested"),
        patch_summary: row.get("patch_summary"),
        created_at: row.get("created_at"),
        finished_at: row.get("finished_at"),
        items,
    })
}

async fn validate_custom_field_patches_db(
    pool: &sqlx::PgPool,
    content_type_token: &str,
    custom_fields: &HashMap<String, BulkFieldPatch>,
) -> Result<(), AppError> {
    if custom_fields.is_empty() {
        return Ok(());
    }
    for (cf_name, patch) in custom_fields {
        if patch.op == BulkPatchOp::Keep {
            continue;
        }
        let def = sqlx::query(
            "SELECT cf.field_type, cf.required, cf.validation_regex, cf.json_schema, cf.is_secret
             FROM core_customfield cf
             JOIN core_customfield_object_types cfot ON cfot.customfield_id = cf.id
             JOIN core_objecttype ct ON ct.id = cfot.objecttype_id
             WHERE cf.name = $1 AND (ct.app_label || '.' || ct.model) = $2
             LIMIT 1",
        )
        .bind(cf_name)
        .bind(content_type_token)
        .fetch_optional(pool)
        .await?;

        let Some(row) = def else {
            return Err(AppError::Validation(format!(
                "Custom field '{cf_name}' is not defined for '{content_type_token}'"
            )));
        };
        let required: bool = row.get("required");
        let field_type: String = row.get("field_type");
        let json_schema: Option<Value> = row.get("json_schema");
        if patch.op == BulkPatchOp::Clear && required {
            return Err(AppError::Validation(format!(
                "Custom field '{cf_name}' is required and cannot be cleared"
            )));
        }
        if patch.op == BulkPatchOp::Set
            && let Some(val) = patch.value.as_ref()
            && field_type == "json"
            && let Some(schema) = json_schema.as_ref()
        {
            validate_against_schema(schema, val, &format!("Custom field '{cf_name}'"))?;
        }
    }
    Ok(())
}

#[utoipa::path(
    post,
    path = "/api/v1/inventory/bulk-mutations/patch",
    tag = "inventory",
    request_body = TypedBulkPatchRequest,
    responses(
        (status = 200, description = "Typed bulk patch preview or operation receipt", body = BulkOperationReceiptResponse),
        (status = "4XX", description = "Bulk patch rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn execute_typed_bulk_patch(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<TypedBulkPatchRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context.clone()), &headers);
    if let Err(err) = ensure_access(&state, &request_context, Action::Update, ResourceType::Inventory).await {
        return handle_app_error(err);
    }

    let spec = match validate_typed_bulk_patch(
        &payload.entity_type,
        &payload.patch,
        &payload.custom_fields,
    ) {
        Ok(s) => s,
        Err(err) => return handle_app_error(err),
    };
    if payload.targets.is_empty() {
        return handle_app_error(AppError::Validation(
            "targets must contain at least one explicit object id".to_string(),
        ));
    }
    if payload.targets.len() > MAX_BULK_TARGETS {
        return handle_app_error(AppError::Validation(format!(
            "targets exceeds maximum batch size of {MAX_BULK_TARGETS}"
        )));
    }
    if let Err(err) =
        validate_custom_field_patches_db(&state.db_pool, spec.content_type_token, &payload.custom_fields)
            .await
    {
        return handle_app_error(err);
    }

    // Idempotency check for non-dry-run requests
    if !payload.dry_run
        && let Some(key) = payload
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        match sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM inventory_bulk_operation WHERE idempotency_key = $1",
        )
        .bind(key)
        .fetch_optional(&state.db_pool)
        .await
        {
            Ok(Some(existing_id)) => match load_bulk_receipt(&state.db_pool, existing_id).await {
                Ok(receipt) => return (StatusCode::OK, Json(receipt)).into_response(),
                Err(err) => return handle_app_error(err),
            },
            Ok(None) => {}
            Err(err) => return handle_app_error(AppError::from(err)),
        }
    }

    let patch_summary = json!({
        "patch": payload.patch,
        "custom_fields": payload.custom_fields,
    });

    if payload.dry_run {
        let mut preview_items = Vec::with_capacity(payload.targets.len());
        let mut failed_count = 0i32;
        for (idx, target) in payload.targets.iter().enumerate() {
            let fetch_sql = format!(
                "SELECT id, name, updated_at, custom_field_data FROM {} WHERE id = $1",
                spec.table
            );
            match sqlx::query(sqlx::AssertSqlSafe(fetch_sql))
                .bind(target.id)
                .fetch_optional(&state.db_pool)
                .await
            {
                Ok(Some(row)) => {
                    let obj_name: String = row.get("name");
                    let updated_at: DateTime<Utc> = row.get("updated_at");
                    if let Some(expected) = target.expected_updated_at
                        && updated_at != expected
                    {
                        failed_count += 1;
                        preview_items.push(BulkOperationItemResponse {
                            item_index: idx as i32,
                            object_id: target.id,
                            object_name: Some(obj_name),
                            status: "failed".to_string(),
                            error_code: Some("CAS_CONFLICT".to_string()),
                            error_message: Some(format!(
                                "Concurrent edit detected (expected {expected}, actual {updated_at})"
                            )),
                            before_snapshot: Some(json!({"updated_at": updated_at})),
                            after_snapshot: None,
                        });
                    } else {
                        preview_items.push(BulkOperationItemResponse {
                            item_index: idx as i32,
                            object_id: target.id,
                            object_name: Some(obj_name),
                            status: "preview".to_string(),
                            error_code: None,
                            error_message: None,
                            before_snapshot: Some(json!({
                                "updated_at": updated_at,
                                "custom_field_data": row.get::<Value, _>("custom_field_data"),
                            })),
                            after_snapshot: Some(patch_summary.clone()),
                        });
                    }
                }
                Ok(None) => {
                    failed_count += 1;
                    preview_items.push(BulkOperationItemResponse {
                        item_index: idx as i32,
                        object_id: target.id,
                        object_name: None,
                        status: "failed".to_string(),
                        error_code: Some("NOT_FOUND".to_string()),
                        error_message: Some("Target object not found".to_string()),
                        before_snapshot: None,
                        after_snapshot: None,
                    });
                }
                Err(err) => return handle_app_error(AppError::from(err)),
            }
        }
        return (
            StatusCode::OK,
            Json(BulkOperationReceiptResponse {
                id: Uuid::new_v4(),
                idempotency_key: payload.idempotency_key,
                entity_type: payload.entity_type,
                status: if failed_count == 0 { "completed" } else { "partial" }.to_string(),
                dry_run: true,
                total_items: preview_items.len() as i32,
                committed_count: 0,
                failed_count,
                cancelled_count: 0,
                cancel_requested: false,
                patch_summary,
                created_at: Utc::now(),
                finished_at: Some(Utc::now()),
                items: preview_items,
            }),
        )
            .into_response();
    }

    let op_id = Uuid::new_v4();
    let actor = caller_label(&auth_context);
    if let Err(err) = sqlx::query(
        "INSERT INTO inventory_bulk_operation
         (id, idempotency_key, entity_type, status, requested_by, total_items, patch_summary)
         VALUES ($1, $2, $3, 'running', $4, $5, $6)",
    )
    .bind(op_id)
    .bind(
        payload
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    )
    .bind(spec.entity_type)
    .bind(&actor)
    .bind(payload.targets.len() as i32)
    .bind(&patch_summary)
    .execute(&state.db_pool)
    .await
    {
        return handle_app_error(AppError::from(err));
    }

    let mut committed_count = 0i32;
    let mut failed_count = 0i32;
    let mut cancelled_count = 0i32;

    for (idx, target) in payload.targets.iter().enumerate() {
        let cancel_requested: bool = sqlx::query_scalar(
            "SELECT cancel_requested FROM inventory_bulk_operation WHERE id = $1",
        )
        .bind(op_id)
        .fetch_one(&state.db_pool)
        .await
        .unwrap_or(false);

        if cancel_requested {
            cancelled_count += 1;
            let _ = sqlx::query(
                "INSERT INTO inventory_bulk_operation_item
                 (operation_id, item_index, object_id, status, error_code, error_message)
                 VALUES ($1, $2, $3, 'cancelled', 'CANCELLED', 'Operation cancelled before item commit')",
            )
            .bind(op_id)
            .bind(idx as i32)
            .bind(target.id)
            .execute(&state.db_pool)
            .await;
            continue;
        }

        match apply_single_bulk_target(&state.db_pool, spec, target, &payload.patch, &payload.custom_fields)
            .await
        {
            Ok((obj_name, before_snap, after_snap)) => {
                committed_count += 1;
                let _ = sqlx::query(
                    "INSERT INTO inventory_bulk_operation_item
                     (operation_id, item_index, object_id, object_name, status, before_snapshot, after_snapshot)
                     VALUES ($1, $2, $3, $4, 'committed', $5, $6)",
                )
                .bind(op_id)
                .bind(idx as i32)
                .bind(target.id)
                .bind(obj_name)
                .bind(before_snap)
                .bind(after_snap)
                .execute(&state.db_pool)
                .await;
            }
            Err((code, msg, obj_name)) => {
                failed_count += 1;
                let _ = sqlx::query(
                    "INSERT INTO inventory_bulk_operation_item
                     (operation_id, item_index, object_id, object_name, status, error_code, error_message)
                     VALUES ($1, $2, $3, $4, 'failed', $5, $6)",
                )
                .bind(op_id)
                .bind(idx as i32)
                .bind(target.id)
                .bind(obj_name)
                .bind(code)
                .bind(msg)
                .execute(&state.db_pool)
                .await;
            }
        }
    }

    let final_status = if cancelled_count > 0 {
        "cancelled"
    } else if failed_count == 0 {
        "completed"
    } else if committed_count > 0 {
        "partial"
    } else {
        "failed"
    };

    let _ = sqlx::query(
        "UPDATE inventory_bulk_operation
         SET status = $2, committed_count = $3, failed_count = $4, cancelled_count = $5, finished_at = NOW()
         WHERE id = $1",
    )
    .bind(op_id)
    .bind(final_status)
    .bind(committed_count)
    .bind(failed_count)
    .bind(cancelled_count)
    .execute(&state.db_pool)
    .await;

    match load_bulk_receipt(&state.db_pool, op_id).await {
        Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(err) => handle_app_error(err),
    }
}

async fn apply_single_bulk_target(
    pool: &sqlx::PgPool,
    spec: &'static BulkEntitySpec,
    target: &BulkPatchTarget,
    patch: &HashMap<String, BulkFieldPatch>,
    custom_fields: &HashMap<String, BulkFieldPatch>,
) -> Result<(String, Value, Value), (&'static str, String, Option<String>)> {
    let mut tx: Transaction<'_, Postgres> = pool
        .begin()
        .await
        .map_err(|e| ("DB_ERROR", e.to_string(), None))?;

    let select_sql = format!(
        "SELECT id, name, updated_at, custom_field_data FROM {} WHERE id = $1 FOR UPDATE",
        spec.table
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(select_sql))
        .bind(target.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| ("DB_ERROR", e.to_string(), None))?
        .ok_or_else(|| ("NOT_FOUND", "Target object not found".to_string(), None))?;

    let obj_name: String = row.get("name");
    let current_updated_at: DateTime<Utc> = row.get("updated_at");
    if let Some(expected) = target.expected_updated_at
        && current_updated_at != expected
    {
        return Err((
            "CAS_CONFLICT",
            format!("Concurrent edit detected (expected {expected}, actual {current_updated_at})"),
            Some(obj_name),
        ));
    }

    let mut cf_map: Map<String, Value> = row
        .get::<Value, _>("custom_field_data")
        .as_object()
        .cloned()
        .unwrap_or_default();
    let before_snap = json!({
        "updated_at": current_updated_at,
        "custom_field_data": cf_map,
    });

    for (cf_key, cf_patch) in custom_fields {
        match cf_patch.op {
            BulkPatchOp::Keep => {}
            BulkPatchOp::Clear => {
                cf_map.remove(cf_key);
            }
            BulkPatchOp::Set => {
                if let Some(v) = cf_patch.value.clone() {
                    cf_map.insert(cf_key.clone(), v);
                }
            }
        }
    }

    // Apply standard column updates one by one inside the same transaction
    for (field_name, field_patch) in patch {
        if field_patch.op == BulkPatchOp::Keep {
            continue;
        }
        let field_spec = spec
            .fields
            .iter()
            .find(|f| f.name == field_name)
            .ok_or_else(|| {
                (
                    "FORBIDDEN_FIELD",
                    format!("Unsupported field '{field_name}'"),
                    Some(obj_name.clone()),
                )
            })?;
        match field_spec.kind {
            BulkFieldKind::Text | BulkFieldKind::Enum => {
                let val: Option<String> = match field_patch.op {
                    BulkPatchOp::Clear => None,
                    BulkPatchOp::Set => field_patch.value.as_ref().and_then(Value::as_str).map(ToString::to_string),
                    BulkPatchOp::Keep => continue,
                };
                let sql = format!(
                    "UPDATE {} SET {} = $2, updated_at = NOW() WHERE id = $1",
                    spec.table, field_spec.column
                );
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(target.id)
                    .bind(val)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| ("CONSTRAINT_ERROR", e.to_string(), Some(obj_name.clone())))?;
            }
            BulkFieldKind::UuidRef => {
                let val: Option<Uuid> = match field_patch.op {
                    BulkPatchOp::Clear => None,
                    BulkPatchOp::Set => {
                        let s = field_patch.value.as_ref().and_then(Value::as_str).unwrap_or("");
                        Some(Uuid::parse_str(s).map_err(|e| {
                            ("VALIDATION_ERROR", e.to_string(), Some(obj_name.clone()))
                        })?)
                    }
                    BulkPatchOp::Keep => continue,
                };
                let sql = format!(
                    "UPDATE {} SET {} = $2, updated_at = NOW() WHERE id = $1",
                    spec.table, field_spec.column
                );
                sqlx::query(sqlx::AssertSqlSafe(sql))
                    .bind(target.id)
                    .bind(val)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| ("CONSTRAINT_ERROR", e.to_string(), Some(obj_name.clone())))?;
            }
        }
    }

    if !custom_fields.is_empty() {
        let sql = format!(
            "UPDATE {} SET custom_field_data = $2, updated_at = NOW() WHERE id = $1",
            spec.table
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(target.id)
            .bind(Value::Object(cf_map.clone()))
            .execute(&mut *tx)
            .await
            .map_err(|e| ("CONSTRAINT_ERROR", e.to_string(), Some(obj_name.clone())))?;
    }

    tx.commit()
        .await
        .map_err(|e| ("DB_ERROR", e.to_string(), Some(obj_name.clone())))?;

    Ok((
        obj_name,
        before_snap,
        json!({ "custom_field_data": cf_map, "applied_fields": patch.keys().collect::<Vec<_>>() }),
    ))
}

#[utoipa::path(
    get,
    path = "/api/v1/inventory/bulk-mutations/operations/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Bulk operation ID")),
    responses(
        (status = 200, description = "Persisted bulk operation receipt", body = BulkOperationReceiptResponse),
        (status = 404, description = "Operation not found", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn get_bulk_operation(
    State(state): State<AppState>,
    RequireAuthenticated(_auth): RequireAuthenticated,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    match load_bulk_receipt(&state.db_pool, id).await {
        Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(err) => handle_app_error(err),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/inventory/bulk-mutations/operations/{id}/cancel",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Bulk operation ID")),
    responses(
        (status = 200, description = "Cancellation requested on bulk operation", body = BulkOperationReceiptResponse),
    ),
)]
pub async fn cancel_bulk_operation(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(err) = ensure_access(&state, &request_context, Action::Update, ResourceType::Inventory).await {
        return handle_app_error(err);
    }

    let updated = sqlx::query(
        "UPDATE inventory_bulk_operation
         SET cancel_requested = TRUE,
             status = CASE WHEN status = 'running' THEN 'cancelled' ELSE status END
         WHERE id = $1",
    )
    .bind(id)
    .execute(&state.db_pool)
    .await;
    if let Err(err) = updated {
        return handle_app_error(AppError::from(err));
    }

    match load_bulk_receipt(&state.db_pool, id).await {
        Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(err) => handle_app_error(err),
    }
}

// ---------------------------------------------------------------------------
// DTOs & Parsers: CSV/YAML Import Preflight (`PIP-383`) & Guarded Apply (`PIP-382`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct ImportPreflightRequest {
    pub entity_type: String,
    pub source_format: String,
    pub mode: String,
    pub content: String,
    #[serde(default)]
    pub column_mapping: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImportRowDiagnostic {
    pub row_number: usize,
    pub field: Option<String>,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ImportPlannedRow {
    pub row_number: usize,
    pub action: String,
    pub object_id: Option<Uuid>,
    pub object_name: String,
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub fields: Map<String, Value>,
    pub blocked: bool,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ImportPlanResponse {
    pub id: Uuid,
    pub entity_type: String,
    pub source_format: String,
    pub mode: String,
    pub file_sha256: String,
    pub schema_digest: String,
    pub plan_digest: String,
    pub total_rows: i32,
    pub valid_rows: i32,
    pub blocked_rows: i32,
    pub status: String,
    pub column_mapping: Value,
    pub planned_rows: Vec<ImportPlannedRow>,
    pub diagnostics: Vec<ImportRowDiagnostic>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize, utoipa::ToSchema)]
pub struct ImportApplyRequest {
    pub expected_file_sha256: String,
    pub expected_schema_digest: String,
    pub expected_plan_digest: String,
    #[serde(default)]
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ImportReceiptResponse {
    pub id: Uuid,
    pub plan_id: Uuid,
    pub idempotency_key: Option<String>,
    pub status: String,
    pub batch_size: i32,
    pub committed_count: i32,
    pub failed_count: i32,
    pub cancelled_count: i32,
    pub batch_results: Value,
    pub cancel_requested: bool,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

fn schema_digest_for_entity(spec: &BulkEntitySpec) -> String {
    let mut parts = vec![spec.entity_type, "id", "name", "slug"];
    for f in spec.fields {
        parts.push(f.name);
    }
    sha256_hex(parts.join("|").as_bytes())
}

/// Bounded RFC 4180 CSV parser returning row maps keyed by header.
pub fn parse_csv_rows(content: &str) -> Result<Vec<Map<String, Value>>, AppError> {
    if content.len() > MAX_IMPORT_BYTES {
        return Err(AppError::Validation(format!(
            "CSV payload exceeds maximum size of {MAX_IMPORT_BYTES} bytes"
        )));
    }
    let mut lines = parse_csv_records(content)?;
    if lines.is_empty() {
        return Err(AppError::Validation("CSV file is empty".to_string()));
    }
    let headers: Vec<String> = lines
        .remove(0)
        .into_iter()
        .map(|h| h.trim().to_string())
        .collect();
    if headers.is_empty() || headers.iter().any(|h| h.is_empty()) {
        return Err(AppError::Validation(
            "CSV header row contains empty column names".to_string(),
        ));
    }
    if lines.len() > MAX_IMPORT_ROWS {
        return Err(AppError::Validation(format!(
            "CSV contains {} rows which exceeds max {MAX_IMPORT_ROWS}",
            lines.len()
        )));
    }
    let mut out = Vec::with_capacity(lines.len());
    for row in lines {
        if row.iter().all(|cell| cell.trim().is_empty()) {
            continue;
        }
        let mut map = Map::new();
        for (idx, header) in headers.iter().enumerate() {
            let cell = row.get(idx).cloned().unwrap_or_default();
            map.insert(header.clone(), Value::String(cell));
        }
        out.push(map);
    }
    Ok(out)
}

fn parse_csv_records(input: &str) -> Result<Vec<Vec<String>>, AppError> {
    let mut records = Vec::new();
    let mut current_row = Vec::new();
    let mut current_field = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current_field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current_field.push(c);
            }
        } else {
            match c {
                '"' => {
                    if !current_field.is_empty() {
                        return Err(AppError::Validation(
                            "Malformed CSV: unexpected quote inside unquoted field".to_string(),
                        ));
                    }
                    in_quotes = true;
                }
                ',' => {
                    current_row.push(std::mem::take(&mut current_field));
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    current_row.push(std::mem::take(&mut current_field));
                    records.push(std::mem::take(&mut current_row));
                }
                '\n' => {
                    current_row.push(std::mem::take(&mut current_field));
                    records.push(std::mem::take(&mut current_row));
                }
                other => current_field.push(other),
            }
        }
    }
    if in_quotes {
        return Err(AppError::Validation(
            "Malformed CSV: unterminated quoted field".to_string(),
        ));
    }
    if !current_field.is_empty() || !current_row.is_empty() {
        current_row.push(current_field);
        records.push(current_row);
    }
    Ok(records)
}

/// Bounded YAML parser rejecting unsafe custom tags and alias bombs.
pub fn parse_yaml_rows(content: &str) -> Result<Vec<Map<String, Value>>, AppError> {
    if content.len() > MAX_IMPORT_BYTES {
        return Err(AppError::Validation(format!(
            "YAML payload exceeds maximum size of {MAX_IMPORT_BYTES} bytes"
        )));
    }
    // Reject unsafe custom YAML tags (`!tag`, `!!python/...`, etc.)
    for (line_idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        if trimmed.contains("!!") || trimmed.starts_with('!') || trimmed.contains(": !") {
            return Err(AppError::Validation(format!(
                "Unsafe YAML tag rejected at line {}",
                line_idx + 1
            )));
        }
    }
    // Reject alias bombs
    let alias_count = content
        .split_whitespace()
        .filter(|tok| tok.starts_with('*') && tok.len() > 1)
        .count();
    if alias_count > MAX_YAML_ALIASES {
        return Err(AppError::Validation(format!(
            "YAML alias count ({alias_count}) exceeds safe limit ({MAX_YAML_ALIASES})"
        )));
    }

    let parsed: Value = serde_yml::from_str(content)
        .map_err(|e| AppError::Validation(format!("Invalid YAML payload: {e}")))?;
    let items = parsed.as_array().ok_or_else(|| {
        AppError::Validation("YAML import root must be a sequence of objects".to_string())
    })?;
    if items.len() > MAX_IMPORT_ROWS {
        return Err(AppError::Validation(format!(
            "YAML contains {} rows which exceeds max {MAX_IMPORT_ROWS}",
            items.len()
        )));
    }
    let mut rows = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let obj = item.as_object().cloned().ok_or_else(|| {
            AppError::Validation(format!("YAML row {} must be a mapping/object", idx + 1))
        })?;
        rows.push(obj);
    }
    Ok(rows)
}

#[utoipa::path(
    post,
    path = "/api/v1/inventory/imports/preflight",
    tag = "inventory",
    request_body = ImportPreflightRequest,
    responses(
        (status = 200, description = "Zero-write import plan with diagnostics and immutable digests", body = ImportPlanResponse),
        (status = "4XX", description = "Import preflight rejected", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn preflight_inventory_import(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ImportPreflightRequest>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context.clone()), &headers);
    let required_action = match payload.mode.as_str() {
        "create" => Action::Create,
        "update" | "upsert" => Action::Update,
        other => {
            return handle_app_error(AppError::Validation(format!(
                "Unsupported import mode '{other}' (expected create, update, or upsert)"
            )));
        }
    };
    if let Err(err) = ensure_access(&state, &request_context, required_action, ResourceType::Inventory).await {
        return handle_app_error(err);
    }

    let spec = match lookup_entity_spec(&payload.entity_type) {
        Ok(s) => s,
        Err(err) => return handle_app_error(err),
    };
    let raw_rows = match payload.source_format.as_str() {
        "csv" => parse_csv_rows(&payload.content),
        "yaml" => parse_yaml_rows(&payload.content),
        other => Err(AppError::Validation(format!(
            "Unsupported source_format '{other}' (expected csv or yaml)"
        ))),
    };
    let raw_rows = match raw_rows {
        Ok(rows) => rows,
        Err(err) => return handle_app_error(err),
    };

    let allowed_cols: HashSet<&str> = std::iter::once("id")
        .chain(std::iter::once("name"))
        .chain(std::iter::once("slug"))
        .chain(spec.fields.iter().map(|f| f.name))
        .collect();

    let mut diagnostics = Vec::new();
    let mut planned_rows = Vec::with_capacity(raw_rows.len());
    let mut seen_keys = HashSet::new();

    for (idx, raw_row) in raw_rows.into_iter().enumerate() {
        let row_num = idx + 1;
        let mut mapped = Map::new();
        let mut row_blocked = false;

        for (src_col, val) in raw_row {
            let target_col = payload
                .column_mapping
                .get(&src_col)
                .cloned()
                .unwrap_or(src_col);
            if !allowed_cols.contains(target_col.as_str()) {
                row_blocked = true;
                diagnostics.push(ImportRowDiagnostic {
                    row_number: row_num,
                    field: Some(target_col.clone()),
                    code: "UNKNOWN_COLUMN".to_string(),
                    message: format!("Unknown column '{target_col}' for '{}'", spec.entity_type),
                });
                continue;
            }
            mapped.insert(target_col, val);
        }

        let explicit_id = mapped
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let name_val = mapped
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let dedup_key = explicit_id
            .map(|s| format!("id:{s}"))
            .or_else(|| name_val.as_ref().map(|n| format!("name:{n}")));

        if let Some(ref k) = dedup_key {
            if !seen_keys.insert(k.clone()) {
                row_blocked = true;
                diagnostics.push(ImportRowDiagnostic {
                    row_number: row_num,
                    field: Some("name".to_string()),
                    code: "DUPLICATE_KEY".to_string(),
                    message: format!("Duplicate target key '{k}' in import file"),
                });
            }
        } else {
            row_blocked = true;
            diagnostics.push(ImportRowDiagnostic {
                row_number: row_num,
                field: Some("name".to_string()),
                code: "MISSING_IDENTITY".to_string(),
                message: "Each row must supply either 'id' or 'name'".to_string(),
            });
        }

        // Validate field values against spec
        for field_spec in spec.fields {
            if let Some(val) = mapped.get(field_spec.name) {
                let s = val.as_str().map(str::trim).unwrap_or("");
                if s.is_empty() {
                    continue;
                }
                match field_spec.kind {
                    BulkFieldKind::Enum if !field_spec.allowed_values.contains(&s) => {
                        row_blocked = true;
                        diagnostics.push(ImportRowDiagnostic {
                            row_number: row_num,
                            field: Some(field_spec.name.to_string()),
                            code: "INVALID_ENUM".to_string(),
                            message: format!("Invalid value '{s}' for '{}'", field_spec.name),
                        });
                    }
                    BulkFieldKind::UuidRef if Uuid::parse_str(s).is_err() => {
                        row_blocked = true;
                        diagnostics.push(ImportRowDiagnostic {
                            row_number: row_num,
                            field: Some(field_spec.name.to_string()),
                            code: "INVALID_UUID".to_string(),
                            message: format!("Invalid UUID '{s}' for '{}'", field_spec.name),
                        });
                    }
                    _ => {}
                }
            }
        }

        // Resolve existing target (zero writes!)
        let mut resolved_id: Option<Uuid> = None;
        let mut resolved_name = name_val.clone().unwrap_or_default();
        let mut expected_updated_at: Option<DateTime<Utc>> = None;

        if let Some(id_str) = explicit_id {
            match Uuid::parse_str(id_str) {
                Ok(uid) => {
                    let sql = format!("SELECT id, name, updated_at FROM {} WHERE id = $1", spec.table);
                    if let Ok(Some(row)) = sqlx::query(sqlx::AssertSqlSafe(sql))
                        .bind(uid)
                        .fetch_optional(&state.db_pool)
                        .await
                    {
                        resolved_id = Some(row.get("id"));
                        resolved_name = row.get("name");
                        expected_updated_at = Some(row.get("updated_at"));
                    }
                }
                Err(_) => {
                    row_blocked = true;
                    diagnostics.push(ImportRowDiagnostic {
                        row_number: row_num,
                        field: Some("id".to_string()),
                        code: "INVALID_UUID".to_string(),
                        message: format!("Invalid target UUID '{id_str}'"),
                    });
                }
            }
        } else if let Some(ref nm) = name_val {
            let sql = format!(
                "SELECT id, name, updated_at FROM {} WHERE name = $1 LIMIT 2",
                spec.table
            );
            if let Ok(rows) = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(nm)
                .fetch_all(&state.db_pool)
                .await
            {
                if rows.len() > 1 {
                    row_blocked = true;
                    diagnostics.push(ImportRowDiagnostic {
                        row_number: row_num,
                        field: Some("name".to_string()),
                        code: "AMBIGUOUS_REFERENCE".to_string(),
                        message: format!("Multiple existing objects match name '{nm}'"),
                    });
                } else if let Some(row) = rows.first() {
                    resolved_id = Some(row.get("id"));
                    resolved_name = row.get("name");
                    expected_updated_at = Some(row.get("updated_at"));
                }
            }
        }

        let action = match (payload.mode.as_str(), resolved_id) {
            ("create", Some(_)) => {
                row_blocked = true;
                diagnostics.push(ImportRowDiagnostic {
                    row_number: row_num,
                    field: Some("name".to_string()),
                    code: "ALREADY_EXISTS".to_string(),
                    message: format!("Object '{resolved_name}' already exists in create mode"),
                });
                "create"
            }
            ("update", None) => {
                row_blocked = true;
                diagnostics.push(ImportRowDiagnostic {
                    row_number: row_num,
                    field: Some("name".to_string()),
                    code: "NOT_FOUND".to_string(),
                    message: format!("Object '{resolved_name}' not found for update mode"),
                });
                "update"
            }
            (_, Some(_)) => "update",
            (_, None) => "create",
        };

        planned_rows.push(ImportPlannedRow {
            row_number: row_num,
            action: action.to_string(),
            object_id: resolved_id,
            object_name: resolved_name,
            expected_updated_at,
            fields: mapped,
            blocked: row_blocked,
        });
    }

    let blocked_rows = planned_rows.iter().filter(|r| r.blocked).count() as i32;
    let valid_rows = (planned_rows.len() as i32) - blocked_rows;
    let status = if blocked_rows > 0 { "blocked" } else { "ready" };
    let file_sha256 = sha256_hex(payload.content.as_bytes());
    let schema_digest = schema_digest_for_entity(spec);
    let planned_json = serde_json::to_value(&planned_rows).unwrap_or_else(|_| json!([]));
    let diagnostics_json = serde_json::to_value(&diagnostics).unwrap_or_else(|_| json!([]));
    let mapping_json = serde_json::to_value(&payload.column_mapping).unwrap_or_else(|_| json!({}));
    let plan_digest = sha256_hex(
        format!(
            "{}:{}:{}:{}:{}",
            spec.entity_type, payload.mode, file_sha256, schema_digest, planned_json
        )
        .as_bytes(),
    );

    let plan_id = Uuid::new_v4();
    let actor = caller_label(&auth_context);
    let created_at: DateTime<Utc> = match sqlx::query_scalar(
        "INSERT INTO inventory_import_plan
         (id, entity_type, source_format, mode, file_sha256, schema_digest, plan_digest,
          total_rows, valid_rows, blocked_rows, status, column_mapping, planned_rows, diagnostics, created_by)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)
         RETURNING created_at",
    )
    .bind(plan_id)
    .bind(spec.entity_type)
    .bind(&payload.source_format)
    .bind(&payload.mode)
    .bind(&file_sha256)
    .bind(&schema_digest)
    .bind(&plan_digest)
    .bind(planned_rows.len() as i32)
    .bind(valid_rows)
    .bind(blocked_rows)
    .bind(status)
    .bind(&mapping_json)
    .bind(&planned_json)
    .bind(&diagnostics_json)
    .bind(&actor)
    .fetch_one(&state.db_pool)
    .await
    {
        Ok(ts) => ts,
        Err(err) => return handle_app_error(AppError::from(err)),
    };

    (
        StatusCode::OK,
        Json(ImportPlanResponse {
            id: plan_id,
            entity_type: spec.entity_type.to_string(),
            source_format: payload.source_format,
            mode: payload.mode,
            file_sha256,
            schema_digest,
            plan_digest,
            total_rows: planned_rows.len() as i32,
            valid_rows,
            blocked_rows,
            status: status.to_string(),
            column_mapping: mapping_json,
            planned_rows,
            diagnostics,
            created_at,
        }),
    )
        .into_response()
}

#[utoipa::path(
    get,
    path = "/api/v1/inventory/imports/plans/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Import plan ID")),
    responses(
        (status = 200, description = "Persisted import plan", body = ImportPlanResponse),
    ),
)]
pub async fn get_import_plan(
    State(state): State<AppState>,
    RequireAuthenticated(_auth): RequireAuthenticated,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let row = match sqlx::query(
        "SELECT id, entity_type, source_format, mode, file_sha256, schema_digest, plan_digest,
                total_rows, valid_rows, blocked_rows, status, column_mapping, planned_rows, diagnostics, created_at
         FROM inventory_import_plan WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db_pool)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return handle_app_error(AppError::NotFound(format!("Import plan '{id}' not found"))),
        Err(err) => return handle_app_error(AppError::from(err)),
    };

    let planned_rows: Vec<ImportPlannedRow> =
        serde_json::from_value(row.get("planned_rows")).unwrap_or_default();
    let diagnostics: Vec<ImportRowDiagnostic> =
        serde_json::from_value(row.get("diagnostics")).unwrap_or_default();

    (
        StatusCode::OK,
        Json(ImportPlanResponse {
            id: row.get("id"),
            entity_type: row.get("entity_type"),
            source_format: row.get("source_format"),
            mode: row.get("mode"),
            file_sha256: row.get("file_sha256"),
            schema_digest: row.get("schema_digest"),
            plan_digest: row.get("plan_digest"),
            total_rows: row.get("total_rows"),
            valid_rows: row.get("valid_rows"),
            blocked_rows: row.get("blocked_rows"),
            status: row.get("status"),
            column_mapping: row.get("column_mapping"),
            planned_rows,
            diagnostics,
            created_at: row.get("created_at"),
        }),
    )
        .into_response()
}

async fn load_import_receipt(
    pool: &sqlx::PgPool,
    receipt_id: Uuid,
) -> Result<ImportReceiptResponse, AppError> {
    let row = sqlx::query(
        "SELECT id, plan_id, idempotency_key, status, batch_size, committed_count, failed_count,
                cancelled_count, batch_results, cancel_requested, created_at, finished_at
         FROM inventory_import_receipt WHERE id = $1",
    )
    .bind(receipt_id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Import receipt '{receipt_id}' not found")))?;

    Ok(ImportReceiptResponse {
        id: row.get("id"),
        plan_id: row.get("plan_id"),
        idempotency_key: row.get("idempotency_key"),
        status: row.get("status"),
        batch_size: row.get("batch_size"),
        committed_count: row.get("committed_count"),
        failed_count: row.get("failed_count"),
        cancelled_count: row.get("cancelled_count"),
        batch_results: row.get("batch_results"),
        cancel_requested: row.get("cancel_requested"),
        created_at: row.get("created_at"),
        finished_at: row.get("finished_at"),
    })
}

#[utoipa::path(
    post,
    path = "/api/v1/inventory/imports/plans/{id}/apply",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Import plan ID")),
    request_body = ImportApplyRequest,
    responses(
        (status = 200, description = "Guarded import apply receipt", body = ImportReceiptResponse),
        (status = "4XX", description = "Apply blocked by drift or policy", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn apply_import_plan(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(plan_id): Path<Uuid>,
    EnvelopeJson(payload): EnvelopeJson<ImportApplyRequest>,
) -> impl IntoResponse {
    // Idempotency receipt recovery first
    if let Some(key) = payload
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Ok(Some(existing_id)) = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM inventory_import_receipt WHERE idempotency_key = $1",
        )
        .bind(key)
        .fetch_optional(&state.db_pool)
        .await
    {
        return match load_import_receipt(&state.db_pool, existing_id).await {
            Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
            Err(err) => handle_app_error(err),
        };
    }

    let request_context = build_request_context(&request_id, Some(auth_context.clone()), &headers);
    let plan_row = match sqlx::query(
        "SELECT entity_type, mode, file_sha256, schema_digest, plan_digest, status, planned_rows
         FROM inventory_import_plan WHERE id = $1",
    )
    .bind(plan_id)
    .fetch_optional(&state.db_pool)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return handle_app_error(AppError::NotFound(format!("Import plan '{plan_id}' not found"))),
        Err(err) => return handle_app_error(AppError::from(err)),
    };

    let entity_type: String = plan_row.get("entity_type");
    let mode: String = plan_row.get("mode");
    let file_sha256: String = plan_row.get("file_sha256");
    let schema_digest: String = plan_row.get("schema_digest");
    let plan_digest: String = plan_row.get("plan_digest");
    let plan_status: String = plan_row.get("status");

    let required_action = if mode == "create" {
        Action::Create
    } else {
        Action::Update
    };
    if let Err(err) = ensure_access(&state, &request_context, required_action, ResourceType::Inventory).await {
        return handle_app_error(err);
    }

    let spec = match lookup_entity_spec(&entity_type) {
        Ok(s) => s,
        Err(err) => return handle_app_error(err),
    };

    // Fail-closed drift guards
    if plan_status != "ready" {
        return handle_app_error(AppError::Conflict(format!(
            "Import plan is in status '{plan_status}' and cannot be applied"
        )));
    }
    if file_sha256 != payload.expected_file_sha256 {
        return handle_app_error(AppError::Conflict(
            "File digest drift detected: expected_file_sha256 does not match plan".to_string(),
        ));
    }
    let live_schema_digest = schema_digest_for_entity(spec);
    if schema_digest != payload.expected_schema_digest || schema_digest != live_schema_digest {
        return handle_app_error(AppError::Conflict(
            "Schema digest drift detected: re-run preflight before applying".to_string(),
        ));
    }
    if plan_digest != payload.expected_plan_digest {
        return handle_app_error(AppError::Conflict(
            "Plan digest drift detected: expected_plan_digest does not match plan".to_string(),
        ));
    }

    let batch_size = payload
        .batch_size
        .unwrap_or(DEFAULT_BATCH_SIZE)
        .clamp(1, MAX_BATCH_SIZE);
    let planned_rows: Vec<ImportPlannedRow> =
        serde_json::from_value(plan_row.get("planned_rows")).unwrap_or_default();

    let receipt_id = Uuid::new_v4();
    let actor = caller_label(&auth_context);
    if let Err(err) = sqlx::query(
        "INSERT INTO inventory_import_receipt
         (id, plan_id, idempotency_key, status, requested_by, batch_size)
         VALUES ($1, $2, $3, 'running', $4, $5)",
    )
    .bind(receipt_id)
    .bind(plan_id)
    .bind(
        payload
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    )
    .bind(&actor)
    .bind(batch_size as i32)
    .execute(&state.db_pool)
    .await
    {
        return handle_app_error(AppError::from(err));
    }

    let mut committed_count = 0i32;
    let mut failed_count = 0i32;
    let mut cancelled_count = 0i32;
    let mut batch_results = Vec::new();

    for (batch_idx, chunk) in planned_rows.chunks(batch_size).enumerate() {
        let cancel_requested: bool = sqlx::query_scalar(
            "SELECT cancel_requested FROM inventory_import_receipt WHERE id = $1",
        )
        .bind(receipt_id)
        .fetch_one(&state.db_pool)
        .await
        .unwrap_or(false);

        if cancel_requested {
            cancelled_count += chunk.len() as i32;
            batch_results.push(json!({
                "batch_index": batch_idx,
                "status": "cancelled",
                "rows": chunk.len(),
            }));
            continue;
        }

        match apply_import_batch(&state.db_pool, spec, chunk).await {
            Ok(applied) => {
                committed_count += applied as i32;
                batch_results.push(json!({
                    "batch_index": batch_idx,
                    "status": "committed",
                    "rows": applied,
                }));
            }
            Err(err_msg) => {
                failed_count += chunk.len() as i32;
                batch_results.push(json!({
                    "batch_index": batch_idx,
                    "status": "rolled_back",
                    "rows": chunk.len(),
                    "error": err_msg,
                }));
            }
        }
    }

    let final_status = if cancelled_count > 0 {
        "cancelled"
    } else if failed_count == 0 {
        "applied"
    } else if committed_count > 0 {
        "partial"
    } else {
        "rolled_back"
    };

    let _ = sqlx::query(
        "UPDATE inventory_import_receipt
         SET status = $2, committed_count = $3, failed_count = $4, cancelled_count = $5,
             batch_results = $6, finished_at = NOW()
         WHERE id = $1",
    )
    .bind(receipt_id)
    .bind(final_status)
    .bind(committed_count)
    .bind(failed_count)
    .bind(cancelled_count)
    .bind(Value::Array(batch_results))
    .execute(&state.db_pool)
    .await;

    if final_status == "applied" {
        let _ = sqlx::query("UPDATE inventory_import_plan SET status = 'applied' WHERE id = $1")
            .bind(plan_id)
            .execute(&state.db_pool)
            .await;
    }

    match load_import_receipt(&state.db_pool, receipt_id).await {
        Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(err) => handle_app_error(err),
    }
}

async fn apply_import_batch(
    pool: &sqlx::PgPool,
    spec: &'static BulkEntitySpec,
    chunk: &[ImportPlannedRow],
) -> Result<usize, String> {
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    for row in chunk {
        if row.action == "update" {
            let obj_id = row
                .object_id
                .ok_or_else(|| format!("Row {} missing resolved object_id", row.row_number))?;
            let check_sql = format!("SELECT updated_at FROM {} WHERE id = $1 FOR UPDATE", spec.table);
            let actual_ts: DateTime<Utc> = sqlx::query_scalar(sqlx::AssertSqlSafe(check_sql))
                .bind(obj_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| format!("Row {} target missing: {e}", row.row_number))?;
            if let Some(expected_ts) = row.expected_updated_at
                && actual_ts != expected_ts
            {
                let _ = tx.rollback().await;
                return Err(format!(
                    "Row {} target '{}' drifted since preflight (CAS mismatch)",
                    row.row_number, row.object_name
                ));
            }
            for field_spec in spec.fields {
                if let Some(val) = row.fields.get(field_spec.name).and_then(Value::as_str) {
                    let trimmed = val.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match field_spec.kind {
                        BulkFieldKind::Text | BulkFieldKind::Enum => {
                            let sql = format!(
                                "UPDATE {} SET {} = $2, updated_at = NOW() WHERE id = $1",
                                spec.table, field_spec.column
                            );
                            sqlx::query(sqlx::AssertSqlSafe(sql))
                                .bind(obj_id)
                                .bind(trimmed)
                                .execute(&mut *tx)
                                .await
                                .map_err(|e| format!("Row {} update failed: {e}", row.row_number))?;
                        }
                        BulkFieldKind::UuidRef => {
                            let uid = Uuid::parse_str(trimmed)
                                .map_err(|e| format!("Row {} invalid uuid: {e}", row.row_number))?;
                            let sql = format!(
                                "UPDATE {} SET {} = $2, updated_at = NOW() WHERE id = $1",
                                spec.table, field_spec.column
                            );
                            sqlx::query(sqlx::AssertSqlSafe(sql))
                                .bind(obj_id)
                                .bind(uid)
                                .execute(&mut *tx)
                                .await
                                .map_err(|e| format!("Row {} update failed: {e}", row.row_number))?;
                        }
                    }
                }
            }
        } else if spec.entity_type == "sites" {
            let name = row
                .fields
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("Row {} missing site name", row.row_number))?;
            let slug = row
                .fields
                .get("slug")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| name.to_lowercase().replace(' ', "-"));
            let status = row
                .fields
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("active");
            let description = row
                .fields
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("");
            sqlx::query(
                "INSERT INTO dcim_site (id, name, slug, status, description)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(Uuid::new_v4())
            .bind(name)
            .bind(slug)
            .bind(status)
            .bind(description)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("Row {} site create failed: {e}", row.row_number))?;
        } else {
            return Err(format!(
                "Row {} create mode for '{}' requires required parent FKs; supply existing object for update or use sites create",
                row.row_number, spec.entity_type
            ));
        }
    }
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(chunk.len())
}

#[utoipa::path(
    get,
    path = "/api/v1/inventory/imports/receipts/{id}",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Import receipt ID")),
    responses(
        (status = 200, description = "Persisted import receipt", body = ImportReceiptResponse),
    ),
)]
pub async fn get_import_receipt(
    State(state): State<AppState>,
    RequireAuthenticated(_auth): RequireAuthenticated,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    match load_import_receipt(&state.db_pool, id).await {
        Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(err) => handle_app_error(err),
    }
}

#[utoipa::path(
    post,
    path = "/api/v1/inventory/imports/receipts/{id}/cancel",
    tag = "inventory",
    params(("id" = Uuid, Path, description = "Import receipt ID")),
    responses(
        (status = 200, description = "Cancellation requested on import receipt", body = ImportReceiptResponse),
    ),
)]
pub async fn cancel_import_receipt(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAuthenticated(auth_context): RequireAuthenticated,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    if let Err(err) = ensure_access(&state, &request_context, Action::Update, ResourceType::Inventory).await {
        return handle_app_error(err);
    }

    let _ = sqlx::query(
        "UPDATE inventory_import_receipt
         SET cancel_requested = TRUE,
             status = CASE WHEN status = 'running' THEN 'cancelled' ELSE status END
         WHERE id = $1",
    )
    .bind(id)
    .execute(&state.db_pool)
    .await;

    match load_import_receipt(&state.db_pool, id).await {
        Ok(receipt) => (StatusCode::OK, Json(receipt)).into_response(),
        Err(err) => handle_app_error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_bulk_patch_enforces_registry_tristate_and_secret_mask_guard() {
        let mut ok_patch = HashMap::new();
        ok_patch.insert(
            "status".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Set,
                value: Some(json!("active")),
            },
        );
        ok_patch.insert(
            "tenant_id".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Clear,
                value: None,
            },
        );
        ok_patch.insert(
            "description".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Keep,
                value: None,
            },
        );
        assert!(validate_typed_bulk_patch("devices", &ok_patch, &HashMap::new()).is_ok());

        // Reject forbidden/unknown field
        let mut forbidden = HashMap::new();
        forbidden.insert(
            "serial_secret_bypass".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Set,
                value: Some(json!("x")),
            },
        );
        assert!(validate_typed_bulk_patch("devices", &forbidden, &HashMap::new()).is_err());

        // Reject clearing non-nullable field (status)
        let mut clear_req = HashMap::new();
        clear_req.insert(
            "status".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Clear,
                value: None,
            },
        );
        assert!(validate_typed_bulk_patch("devices", &clear_req, &HashMap::new()).is_err());

        // Reject null with op='set'
        let mut null_set = HashMap::new();
        null_set.insert(
            "tenant_id".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Set,
                value: Some(Value::Null),
            },
        );
        assert!(validate_typed_bulk_patch("devices", &null_set, &HashMap::new()).is_err());

        // Reject secret mask sentinel in custom_fields
        let mut cf_mask = HashMap::new();
        cf_mask.insert(
            "api_token".to_string(),
            BulkFieldPatch {
                op: BulkPatchOp::Set,
                value: Some(json!("••••••••")),
            },
        );
        assert!(validate_typed_bulk_patch("devices", &HashMap::new(), &cf_mask).is_err());
    }

    #[test]
    fn csv_and_yaml_parsers_enforce_bounds_and_reject_unsafe_tags_and_aliases() {
        let rows = parse_csv_rows("name,status,description\n\"edge-01\",active,\"Core, DC1\"\n")
            .expect("valid CSV");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], json!("edge-01"));
        assert_eq!(rows[0]["description"], json!("Core, DC1"));

        let yaml_rows =
            parse_yaml_rows("- name: site-a\n  status: active\n").expect("valid YAML");
        assert_eq!(yaml_rows.len(), 1);
        assert_eq!(yaml_rows[0]["name"], json!("site-a"));

        assert!(parse_yaml_rows("- name: !!python/object/apply:os.system ['id']").is_err());
        assert!(parse_yaml_rows("- name: !custom value").is_err());

        let mut alias_bomb = String::from("- &a { name: x }\n");
        for _ in 0..40 {
            alias_bomb.push_str("- *a\n");
        }
        assert!(parse_yaml_rows(&alias_bomb).is_err());
    }
}
