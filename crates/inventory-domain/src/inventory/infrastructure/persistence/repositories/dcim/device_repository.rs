use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

use super::super::super::list_query::{
    ListColumn, push_custom_field_filters, push_id_filter, push_string_in, push_uuid_in,
};
use super::super::repository::{DeviceFilter, DeviceListProjection, DeviceRepository};
use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::custom_fields::domain::ApplicabilitySqlSubject;
use crate::errors::AppError;
use crate::inventory::application::{InventoryMutationAuthorizer, IpamService};
use crate::inventory::domain::{Device, DeviceListView};
use crate::shared::list_query::WhereState;
use crate::shared::list_query::{ListValueType, push_list_ordering};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

/// Facet columns of `dcim_device` (aliased `d`) for the row-visibility predicate.
const DEVICE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "d.id",
    object_type: "'dcim.device'",
    role_id: "d.role_id",
    site_id: "d.site_id",
    region_id: "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = d.site_id)",
    tenant_id: "d.tenant_id",
    platform_id: "d.platform_id",
    cluster_id: "d.cluster_id",
    status: "d.status",
    inventory_attributes: None,
};

fn push_field_visibility(builder: &mut QueryBuilder<Postgres>, filter: &DeviceFilter) {
    push_visibility_expr(
        builder,
        filter
            .custom_field_visibility
            .as_ref()
            .unwrap_or(&VisibilityPredicate::Never),
        &DEVICE_VISIBILITY_COLUMNS,
    );
}

pub const DEVICE_COLUMNS: &[ListColumn] = &[
    ListColumn::sortable("name", "d.name", "name"),
    ListColumn::enum_filter("status", "d.status", "d.status", "status"),
    ListColumn::sortable("serial", "d.serial", "inventory.resources.fields.serial"),
    ListColumn::fk_filter(
        "site",
        "s.name",
        "site_id",
        "d.site_id",
        "Sites",
        "inventory.resources.fields.site",
    ),
    ListColumn::fk_filter(
        "role",
        "r.name",
        "role_id",
        "d.role_id",
        "Device Roles",
        "inventory.resources.fields.role",
    ),
    ListColumn::fk_filter(
        "device_type",
        "dt.model",
        "device_type_id",
        "d.device_type_id",
        "Device Types",
        "inventory.resources.fields.deviceType",
    ),
    ListColumn::fk_filter(
        "platform",
        "pl.name",
        "platform_id",
        "d.platform_id",
        "Platforms",
        "inventory.resources.fields.platform",
    ),
    ListColumn::fk_filter(
        "tenant",
        "t.name",
        "tenant_id",
        "d.tenant_id",
        "Tenants",
        "inventory.resources.fields.tenant",
    ),
    ListColumn::fk_filter(
        "rack",
        "rack.name",
        "rack_id",
        "d.rack_id",
        "Racks",
        "inventory.resources.fields.rack",
    ),
    ListColumn::sortable(
        "primary_ip",
        "COALESCE(d.primary_ip4_id::text, d.primary_ip6_id::text)",
        "inventory.resources.fields.primaryIp",
    ),
    ListColumn::sortable(
        "asset_tag",
        "d.asset_tag",
        "inventory.resources.fields.assetTag",
    ),
    ListColumn::sortable(
        "position",
        "d.position",
        "inventory.resources.fields.position",
    )
    .with_value_type(ListValueType::Decimal),
    ListColumn::sortable("face", "d.face", "inventory.resources.fields.face"),
    ListColumn::sortable("airflow", "d.airflow", "inventory.resources.fields.airflow"),
];

/// Canonical content-type token of a Device, as the registry publishes it.
const DEVICE_OBJECT_TYPE: &str = "dcim.device";

/// One Device reference whose newly attached or moved value needs the
/// referenced row's persisted read authority.
#[derive(Clone, Copy)]
struct DeviceReference {
    field: &'static str,
    table: &'static str,
    object_type: &'static str,
}

impl DeviceReference {
    const SITE: Self = Self {
        field: "site_id",
        table: "dcim_site",
        object_type: "dcim.site",
    };
    const TENANT: Self = Self {
        field: "tenant_id",
        table: "tenancy_tenant",
        object_type: "tenancy.tenant",
    };
    const ROLE: Self = Self {
        field: "role_id",
        table: "dcim_devicerole",
        object_type: "dcim.devicerole",
    };
    const DEVICE_TYPE: Self = Self {
        field: "device_type_id",
        table: "dcim_devicetype",
        object_type: "dcim.devicetype",
    };
    const PLATFORM: Self = Self {
        field: "platform_id",
        table: "dcim_platform",
        object_type: "dcim.platform",
    };
    const RACK: Self = Self {
        field: "rack_id",
        table: "dcim_rack",
        object_type: "dcim.rack",
    };
}

/// Policy attributes of one locked `dcim_device` row, matching the registry
/// projection (`site_id`, `role_id`, `tenant_id`, `status`) plus the canonical
/// discriminator. Never `to_jsonb(dcim_device)`, which carries custom-field data.
fn device_policy_attributes(
    site_id: Option<Uuid>,
    role_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    status: &str,
) -> serde_json::Value {
    json!({
        "object_type": DEVICE_OBJECT_TYPE,
        "site_id": site_id.map(|id| id.to_string()),
        "role_id": role_id.map(|id| id.to_string()),
        "tenant_id": tenant_id.map(|id| id.to_string()),
        "status": status,
    })
}

/// Writable identity and reference columns of one locked `dcim_device` row.
#[derive(sqlx::FromRow)]
struct DeviceMutationPreimage {
    site_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    role_id: Option<Uuid>,
    device_type_id: Option<Uuid>,
    platform_id: Option<Uuid>,
    rack_id: Option<Uuid>,
    status: String,
}

async fn load_device_preimage(
    transaction: &mut Transaction<'_, Postgres>,
    device_id: Uuid,
) -> Result<Option<DeviceMutationPreimage>, AppError> {
    sqlx::query_as::<_, DeviceMutationPreimage>(
        "SELECT site_id, tenant_id, role_id, device_type_id, platform_id, rack_id, status \
         FROM dcim_device WHERE id = $1 FOR UPDATE",
    )
    .bind(device_id)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(crate::errors::classify_sqlx_error_owned)
}

/// Validate one attached Device reference against its persisted row, then
/// authorize `Read` on that row's canonical policy identity.
async fn authorize_device_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    reference: DeviceReference,
    id: Uuid,
) -> Result<(), AppError> {
    let attributes = if reference.object_type == "dcim.site" {
        let row: Option<(Option<Uuid>, String)> =
            sqlx::query_as("SELECT tenant_id, status FROM dcim_site WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut **transaction)
                .await
                .map_err(crate::errors::classify_sqlx_error_owned)?;
        let Some((tenant_id, status)) = row else {
            return Err(AppError::Validation(format!(
                "{} reference does not exist",
                reference.field
            )));
        };
        json!({
            "object_type": reference.object_type,
            "tenant_id": tenant_id.map(|value| value.to_string()),
            "status": status,
        })
    } else {
        let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
        query
            .push(reference.table)
            .push(" WHERE id = ")
            .push_bind(id);
        let exists: Option<Uuid> = query
            .build_query_scalar()
            .fetch_optional(&mut **transaction)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        if exists.is_none() {
            return Err(AppError::Validation(format!(
                "{} reference does not exist",
                reference.field
            )));
        }
        json!({"object_type": reference.object_type})
    };
    authorize
        .authorize(transaction.as_mut(), Action::Read, id, attributes)
        .await
}

async fn authorize_new_device_references(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    device: &Device,
    previous: Option<&DeviceMutationPreimage>,
) -> Result<(), AppError> {
    let create = previous.is_none();
    if let Some(id) = device.site_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.site_id))
    {
        authorize_device_reference(transaction, authorize, DeviceReference::SITE, id).await?;
    }
    if let Some(id) = device.tenant_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.tenant_id))
    {
        authorize_device_reference(transaction, authorize, DeviceReference::TENANT, id).await?;
    }
    if let Some(id) = device.role_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.role_id))
    {
        authorize_device_reference(transaction, authorize, DeviceReference::ROLE, id).await?;
    }
    if let Some(id) = device.device_type_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.device_type_id))
    {
        authorize_device_reference(transaction, authorize, DeviceReference::DEVICE_TYPE, id)
            .await?;
    }
    if let Some(id) = device.platform_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.platform_id))
    {
        authorize_device_reference(transaction, authorize, DeviceReference::PLATFORM, id).await?;
    }
    if let Some(id) = device.rack_id
        && (create || Some(id) != previous.and_then(|preimage| preimage.rack_id))
    {
        authorize_device_reference(transaction, authorize, DeviceReference::RACK, id).await?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct RackPlacementCandidate<'a> {
    position: f64,
    face: Option<&'a str>,
    u_height: f64,
    is_full_depth: bool,
}

#[derive(Debug, Clone)]
struct RackPlacementPeer {
    name: String,
    position: f64,
    face: Option<String>,
    u_height: f64,
    is_full_depth: bool,
}

fn normalize_rack_face(face: Option<&str>) -> Option<&'static str> {
    match face
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("front") => Some("front"),
        Some("rear") => Some("rear"),
        _ => None,
    }
}

/// Pure rack placement validator shared by create/update writes (PIP-401).
/// Enforces rack bounds (`starting_unit..starting_unit + rack_u_height - 1`),
/// valid face (`front`/`rear`), same-face overlap, and full-depth cross-face blocking.
fn check_rack_placement(
    rack_u_height: i32,
    starting_unit: i32,
    candidate: &RackPlacementCandidate<'_>,
    peers: &[RackPlacementPeer],
) -> Result<(), AppError> {
    if rack_u_height <= 0 {
        return Err(AppError::Validation(
            "Target rack has an invalid U height".to_string(),
        ));
    }
    if !candidate.position.is_finite() || candidate.position.fract() != 0.0 {
        return Err(AppError::Validation(
            "Rack position must be a whole unit number".to_string(),
        ));
    }
    let u_height = if candidate.u_height.is_finite() && candidate.u_height >= 0.0 {
        candidate.u_height
    } else {
        1.0
    };
    if u_height == 0.0 {
        return Err(AppError::Validation(
            "Zero-U devices cannot be assigned a rack unit position".to_string(),
        ));
    }
    let Some(cand_face) = normalize_rack_face(candidate.face) else {
        return Err(AppError::Validation(
            "Rack face must be `front` or `rear` when position is set".to_string(),
        ));
    };

    let start = candidate.position as i32;
    let span = u_height.ceil().max(1.0) as i32;
    let end = start + span - 1;
    let min_unit = starting_unit;
    let max_unit = starting_unit + rack_u_height - 1;
    if start < min_unit || end > max_unit {
        return Err(AppError::Validation(format!(
            "Position U{start}..U{end} exceeds rack bounds U{min_unit}..U{max_unit}"
        )));
    }

    for peer in peers {
        if !peer.position.is_finite() || peer.u_height <= 0.0 {
            continue;
        }
        let Some(peer_face) = normalize_rack_face(peer.face.as_deref()) else {
            continue;
        };
        let peer_start = peer.position.floor() as i32;
        let peer_span = peer.u_height.ceil().max(1.0) as i32;
        let peer_end = peer_start + peer_span - 1;
        let units_overlap = start <= peer_end && peer_start <= end;
        let faces_conflict =
            cand_face == peer_face || candidate.is_full_depth || peer.is_full_depth;
        if units_overlap && faces_conflict {
            return Err(AppError::Conflict(format!(
                "Rack unit collision at U{start}..U{end} ({cand_face}) with `{}` at U{peer_start}..U{peer_end} ({peer_face})",
                peer.name
            )));
        }
    }

    Ok(())
}

/// Lock the target rack row (`FOR UPDATE`) and validate bounds, face, full-depth,
/// and concurrent U collisions inside the active mutation transaction.
async fn validate_rack_placement_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    device: &Device,
) -> Result<(), AppError> {
    let Some(rack_id) = device.rack_id else {
        if device.position.is_some() {
            return Err(AppError::Validation(
                "Rack position requires a rack".to_string(),
            ));
        }
        return Ok(());
    };
    let Some(position) = device.position else {
        return Ok(());
    };

    let rack_row =
        sqlx::query("SELECT u_height, starting_unit FROM dcim_rack WHERE id = $1 FOR UPDATE")
            .bind(rack_id)
            .fetch_optional(&mut **transaction)
            .await?
            .ok_or_else(|| AppError::NotFound("Rack not found".to_string()))?;
    let rack_u_height: i32 = col(&rack_row, "u_height")?;
    let starting_unit: i32 = col(&rack_row, "starting_unit")?;

    let (u_height, is_full_depth) = if let Some(device_type_id) = device.device_type_id {
        if let Some(dt_row) = sqlx::query(
            "SELECT u_height::float8 AS u_height, is_full_depth FROM dcim_devicetype WHERE id = $1",
        )
        .bind(device_type_id)
        .fetch_optional(&mut **transaction)
        .await?
        {
            (
                col::<f64>(&dt_row, "u_height")?,
                col::<bool>(&dt_row, "is_full_depth")?,
            )
        } else {
            (1.0, true)
        }
    } else {
        (1.0, true)
    };

    let peer_rows = sqlx::query(
        r#"
        SELECT COALESCE(d.name, d.id::text) AS name,
               d."position"::float8 AS position,
               d.face,
               COALESCE(dt.u_height::float8, 1.0) AS u_height,
               COALESCE(dt.is_full_depth, true) AS is_full_depth
        FROM dcim_device d
        LEFT JOIN dcim_devicetype dt ON dt.id = d.device_type_id
        WHERE d.rack_id = $1
          AND d.id <> $2
          AND d."position" IS NOT NULL
        "#,
    )
    .bind(rack_id)
    .bind(device.id)
    .fetch_all(&mut **transaction)
    .await?;

    let mut peers = Vec::with_capacity(peer_rows.len());
    for row in &peer_rows {
        peers.push(RackPlacementPeer {
            name: col(row, "name")?,
            position: col(row, "position")?,
            face: col(row, "face")?,
            u_height: col(row, "u_height")?,
            is_full_depth: col(row, "is_full_depth")?,
        });
    }

    check_rack_placement(
        rack_u_height,
        starting_unit,
        &RackPlacementCandidate {
            position,
            face: device.face.as_deref(),
            u_height,
            is_full_depth,
        },
        &peers,
    )
}

#[derive(Clone)]
pub struct SqlxDeviceRepository {
    pool: PgPool,
}

impl SqlxDeviceRepository {
    pub async fn collected_host_fields(
        &self,
        id: Uuid,
    ) -> Result<Vec<crate::inventory::domain::collected_presence::CollectedHostField>, AppError>
    {
        super::super::native::host_provenance::read(&self.pool, id, false).await
    }
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Build the REST-facing update without overwriting collected facts.
    ///
    /// `DevicePayload` can update every column emitted below (nullable payload
    /// fields intentionally keep their existing PUT semantics, including
    /// clearing a value). Inventory-only facts absent from that payload are not
    /// emitted at all, so editing a device cannot erase them. Primary IP is
    /// likewise omitted because `IpamService::set_primary_ip_for_device_in_transaction` owns
    /// that update.
    fn build_update_query(device: &Device) -> Result<QueryBuilder<Postgres>, AppError> {
        let site_id = device
            .site_id
            .ok_or_else(|| AppError::Validation("Site is required for device".to_string()))?;
        let role_id = device
            .role_id
            .ok_or_else(|| AppError::Validation("Device role is required".to_string()))?;
        let device_type_id = device
            .device_type_id
            .ok_or_else(|| AppError::Validation("Device type is required".to_string()))?;

        let mut builder = QueryBuilder::<Postgres>::new("UPDATE dcim_device SET name = ");
        builder.push_bind(device.name.clone());
        builder.push(", site_id = ");
        builder.push_bind(site_id);
        builder.push(", tenant_id = ");
        builder.push_bind(device.tenant_id);
        builder.push(", role_id = ");
        builder.push_bind(role_id);
        builder.push(", device_type_id = ");
        builder.push_bind(device_type_id);
        builder.push(", status = ");
        builder.push_bind(
            device
                .status
                .clone()
                .unwrap_or_else(|| "active".to_string()),
        );
        builder.push(", platform_id = ");
        builder.push_bind(device.platform_id);
        builder.push(", rack_id = ");
        builder.push_bind(device.rack_id);
        builder.push(", serial = ");
        builder.push_bind(device.serial.clone().unwrap_or_default());
        builder.push(", asset_tag = ");
        builder.push_bind(device.asset_tag.clone());
        builder.push(", \"position\" = ");
        builder.push_bind(device.position);
        builder.push(", face = ");
        builder.push_bind(device.face.clone());
        builder.push(", airflow = ");
        builder.push_bind(device.airflow.clone());
        crate::inventory::domain::dcim::cooling::validate_cooling_method(
            device.cooling_method.as_deref(),
        )?;
        builder.push(", cooling_method = ");
        builder.push_bind(device.cooling_method.clone());
        builder.push(", description = ");
        builder.push_bind(device.description.clone().unwrap_or_default());
        builder.push(", comments = ");
        builder.push_bind(device.comments.clone().unwrap_or_default());
        builder.push(", local_context_data = ");
        builder.push_bind(device.local_context_data.clone());
        builder.push(", custom_field_data = COALESCE(");
        builder.push_bind(device.custom_fields.clone());
        builder.push(", custom_field_data)");

        builder.push(" WHERE id = ");
        builder.push_bind(device.id);
        Ok(builder)
    }

    fn selected_columns(projection: DeviceListProjection) -> Vec<&'static str> {
        let mut columns = vec![
            "id",
            "external_id",
            "name",
            "site_id",
            "tenant_id",
            "role_id",
            "device_type_id",
            "platform_id",
            "rack_id",
            "cluster_id",
            "virtual_chassis_id",
            "serial",
            "asset_tag",
            // NUMERIC does not decode into f64 — without this cast the read
            // fails (and used to silently decay to None under `.ok()`).
            "\"position\"::float8 AS \"position\"",
            "face",
            "vc_position",
            "vc_priority",
            "airflow",
            "cooling_method",
            "(SELECT COUNT(*) FROM dcim_coolingintake WHERE device_id=dcim_device.id) AS cooling_intake_count",
            "(SELECT COUNT(*) FROM dcim_coolingoutflow WHERE device_id=dcim_device.id) AS cooling_outflow_count",
            "description",
            "comments",
            "config_template_id",
            "local_context_data",
            "tags",
            "custom_field_data",
            "piping_synced_at",
        ];
        if projection.include_status {
            columns.push("status");
        }
        if projection.include_primary_ip4_id {
            columns.push("primary_ip4_id");
        }
        if projection.include_primary_ip6_id {
            columns.push("primary_ip6_id");
        }
        columns
    }

    fn push_select_columns(builder: &mut QueryBuilder<Postgres>, projection: DeviceListProjection) {
        builder.push("SELECT ");
        builder.push(Self::selected_columns(projection).join(", "));
        builder.push(" FROM dcim_device");
    }

    /// The projection every fixed-SELECT caller of `parse_device_row` uses:
    /// all three optional columns present.
    const FULL_PROJECTION: DeviceListProjection = DeviceListProjection {
        include_status: true,
        include_primary_ip4_id: true,
        include_primary_ip6_id: true,
    };

    /// Parse a device row against the projection that produced it.
    ///
    /// `status` / `primary_ip4_id` / `primary_ip6_id` are only selected when
    /// the projection asks for them, so their absence is a stated fact the
    /// parser handles by construction — not a swallowed decode error. Every
    /// column the projection did select reads through `col`, which fails with
    /// the column name on a mismatch instead of decaying to `None`.
    fn parse_device_row(row: &PgRow, projection: DeviceListProjection) -> Result<Device, AppError> {
        let id: Uuid = col(row, "id")?;
        let name: Option<String> = col(row, "name")?;
        Ok(Device {
            id,
            external_id: col(row, "external_id")?,
            name: name.unwrap_or_else(|| id.to_string()),
            site_id: Some(col(row, "site_id")?),
            tenant_id: col(row, "tenant_id")?,
            role_id: Some(col(row, "role_id")?),
            device_type_id: Some(col(row, "device_type_id")?),
            status: if projection.include_status {
                col(row, "status")?
            } else {
                None
            },
            primary_ip4_id: if projection.include_primary_ip4_id {
                col(row, "primary_ip4_id")?
            } else {
                None
            },
            primary_ip6_id: if projection.include_primary_ip6_id {
                col(row, "primary_ip6_id")?
            } else {
                None
            },
            platform_id: col(row, "platform_id")?,
            rack_id: col(row, "rack_id")?,
            cluster_id: col(row, "cluster_id")?,
            virtual_chassis_id: col(row, "virtual_chassis_id")?,
            serial: col(row, "serial")?,
            asset_tag: col(row, "asset_tag")?,
            position: col(row, "position")?,
            face: col(row, "face")?,
            vc_position: col(row, "vc_position")?,
            vc_priority: col(row, "vc_priority")?,
            airflow: col(row, "airflow")?,
            cooling_method: col(row, "cooling_method")?,
            cooling_intake_count: col(row, "cooling_intake_count")?,
            cooling_outflow_count: col(row, "cooling_outflow_count")?,
            description: col(row, "description")?,
            comments: col(row, "comments")?,
            config_template_id: col(row, "config_template_id")?,
            local_context_data: col(row, "local_context_data")?,
            tags: col(row, "tags")?,
            custom_fields: col(row, "custom_field_data")?,
            piping_synced_at: col(row, "piping_synced_at")?,
            piping_connection_profile_ids: Vec::new(),
        })
    }
}

impl DeviceRepository for SqlxDeviceRepository {
    async fn get_by_id(&self, device_id: Uuid) -> Result<Option<Device>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT id, external_id, name, site_id, tenant_id, role_id, device_type_id, status,
                   primary_ip4_id, primary_ip6_id, platform_id, rack_id, cluster_id,
                   virtual_chassis_id, serial, asset_tag, "position"::float8 AS "position", face,
                    vc_position, vc_priority, airflow, cooling_method,
                    (SELECT COUNT(*) FROM dcim_coolingintake WHERE device_id=dcim_device.id) AS cooling_intake_count,
                    (SELECT COUNT(*) FROM dcim_coolingoutflow WHERE device_id=dcim_device.id) AS cooling_outflow_count,
                    description, comments,
                   config_template_id, local_context_data, tags, custom_field_data,
                   piping_synced_at
            FROM dcim_device
            WHERE id = $1
            "#,
        )
        .bind(device_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| AppError::Database(format!("Failed to load device: {}", e)))?;

        match row {
            Some(row) => Ok(Some(Self::parse_device_row(&row, Self::FULL_PROJECTION)?)),
            None => Ok(None),
        }
    }

    async fn list_paginated(
        &self,
        filter: DeviceFilter,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Device>, AppError> {
        self.list_paginated_projected(
            filter,
            DeviceListProjection {
                include_status: true,
                include_primary_ip4_id: true,
                include_primary_ip6_id: true,
            },
            limit,
            offset,
        )
        .await
    }

    async fn list_paginated_projected(
        &self,
        filter: DeviceFilter,
        projection: DeviceListProjection,
        limit: Option<u32>,
        offset: Option<u32>,
    ) -> Result<Vec<Device>, AppError> {
        let resolved_limit = clamp_limit(limit);
        let resolved_offset = clamp_offset(offset);
        let selected_columns = Self::selected_columns(projection);
        tracing::debug!(
            target: "piping_backend::contexts::inventory::infrastructure::persistence::repositories::dcim::device_repository",
            operation = "inventory.devices.list_paginated_projected",
            columns = %selected_columns.join(","),
            filter_tenant = !filter.tenant_id.is_empty(),
            filter_site = !filter.site_id.is_empty(),
            filter_region = filter.region_id.is_some(),
            filter_role = !filter.role_id.is_empty(),
            filter_cluster = !filter.cluster_id.is_empty(),
            filter_rack = !filter.rack_id.is_empty(),
            filter_location = !filter.location_id.is_empty(),
            filter_status = !filter.status.is_empty(),
            limit = resolved_limit,
            offset = resolved_offset,
            "Inventory device list projection prepared"
        );

        let mut builder = QueryBuilder::<Postgres>::new("");
        if filter.ordering.is_some() {
            builder.push("SELECT d.* FROM (");
        }
        Self::push_select_columns(
            &mut builder,
            if filter.ordering.is_some() {
                Self::FULL_PROJECTION
            } else {
                projection
            },
        );
        let has_filter = filter.ids.is_some()
            || !filter.tenant_id.is_empty()
            || !filter.site_id.is_empty()
            || filter.region_id.is_some()
            || !filter.role_id.is_empty()
            || !filter.cluster_id.is_empty()
            || !filter.rack_id.is_empty()
            || !filter.location_id.is_empty()
            || !filter.status.is_empty()
            || !filter.custom_fields.is_empty();
        if has_filter {
            builder.push(" WHERE ");
            let mut where_state = WhereState::after_where();

            push_id_filter(&mut builder, &mut where_state, "id", filter.ids.as_deref());

            push_uuid_in(
                &mut builder,
                &mut where_state,
                "tenant_id",
                &filter.tenant_id,
            );
            push_uuid_in(&mut builder, &mut where_state, "site_id", &filter.site_id);

            if let Some(region_id) = filter.region_id {
                where_state.and(&mut builder);
                builder.push("site_id IN (SELECT id FROM dcim_site WHERE region_id = ");
                builder.push_bind(region_id);
                builder.push(")");
            }

            push_uuid_in(&mut builder, &mut where_state, "role_id", &filter.role_id);
            push_uuid_in(
                &mut builder,
                &mut where_state,
                "cluster_id",
                &filter.cluster_id,
            );
            push_uuid_in(&mut builder, &mut where_state, "rack_id", &filter.rack_id);
            push_uuid_in(
                &mut builder,
                &mut where_state,
                "location_id",
                &filter.location_id,
            );
            push_string_in(&mut builder, &mut where_state, "status", &filter.status);
            push_custom_field_filters(
                &mut builder,
                &mut where_state,
                "custom_field_data",
                "id",
                &filter.custom_fields,
                |builder| {
                    builder.push(
                        "EXISTS (SELECT 1 FROM dcim_device d WHERE d.id = dcim_device.id AND ",
                    );
                    push_field_visibility(builder, &filter);
                    builder.push(")");
                },
            );
        }

        if let Some(ordering) = &filter.ordering {
            builder.push(") d LEFT JOIN dcim_site s ON s.id=d.site_id LEFT JOIN tenancy_tenant t ON t.id=d.tenant_id LEFT JOIN dcim_devicerole r ON r.id=d.role_id LEFT JOIN dcim_devicetype dt ON dt.id=d.device_type_id LEFT JOIN dcim_platform pl ON pl.id=d.platform_id LEFT JOIN dcim_rack rack ON rack.id=d.rack_id");
            push_list_ordering(
                &mut builder,
                ordering,
                "d.custom_field_data",
                ApplicabilitySqlSubject::Device,
                "d.id",
                &[],
                |builder| {
                    push_field_visibility(builder, &filter);
                    Ok(())
                },
            )?;
        } else {
            builder.push(" ORDER BY name, id");
        }
        builder.push(" LIMIT ");
        builder.push_bind(resolved_limit as i64);
        builder.push(" OFFSET ");
        builder.push_bind(resolved_offset as i64);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list devices: {}", e)))?;

        rows.iter()
            .map(|row| Self::parse_device_row(row, projection))
            .collect::<Result<Vec<Device>, AppError>>()
    }

    async fn list_hydrated(
        &self,
        filter: DeviceFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        search: Option<&str>,
    ) -> Result<(Vec<DeviceListView>, i64), AppError> {
        let resolved_limit = clamp_limit(limit) as i64;
        let resolved_offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new(
            r#"
            SELECT d.id, d.name, d.status,
                   d.site_id, s.name AS site_name,
                   d.tenant_id, t.name AS tenant_name,
                   d.role_id, r.name AS role_name,
                   d.device_type_id, dt.model AS device_type_name,
                   d.platform_id, pl.name AS platform_name,
                   d.rack_id, rack.name AS rack_name,
                   d.primary_ip4_id, d.primary_ip6_id,
                   d.serial, d.asset_tag, d.position::float8 AS position,
                    d.face, d.airflow, "#,
        );
        builder.push("CASE WHEN ");
        push_field_visibility(&mut builder, &filter);
        builder.push(" THEN COALESCE(d.custom_field_data, '{}'::jsonb) END AS custom_field_data,");
        builder.push(r#"
                    d.cooling_method,
                    (SELECT COUNT(*) FROM dcim_coolingintake WHERE device_id=d.id) AS cooling_intake_count,
                    (SELECT COUNT(*) FROM dcim_coolingoutflow WHERE device_id=d.id) AS cooling_outflow_count,
                   COUNT(*) OVER() AS total_count
            FROM dcim_device d
            LEFT JOIN dcim_site s ON s.id = d.site_id
            LEFT JOIN tenancy_tenant t ON t.id = d.tenant_id
            LEFT JOIN dcim_devicerole r ON r.id = d.role_id
            LEFT JOIN dcim_devicetype dt ON dt.id = d.device_type_id
            LEFT JOIN dcim_platform pl ON pl.id = d.platform_id
            LEFT JOIN dcim_rack rack ON rack.id = d.rack_id
            "#,
        );

        push_device_list_filters(&mut builder, &filter, search);

        if let Some(ordering) = &filter.ordering {
            push_list_ordering(
                &mut builder,
                ordering,
                "d.custom_field_data",
                ApplicabilitySqlSubject::Device,
                "d.id",
                &[],
                |builder| {
                    push_field_visibility(builder, &filter);
                    Ok(())
                },
            )?;
        } else {
            builder.push(" ORDER BY d.name COLLATE public.natural_sort ASC NULLS LAST, d.id ASC");
        }
        builder.push(" LIMIT ");
        builder.push_bind(resolved_limit);
        builder.push(" OFFSET ");
        builder.push_bind(resolved_offset);

        let rows =
            builder.build().fetch_all(&self.pool).await.map_err(|e| {
                AppError::Database(format!("Failed to list devices hydrated: {}", e))
            })?;

        // `unwrap_or(0)` on the window count would report an empty first page
        // on a decode error instead of failing; read it like every other column.
        let total: i64 = match rows.first() {
            Some(row) => col(row, "total_count")?,
            None if resolved_offset > 0 => {
                let mut count = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_device d");
                push_device_list_filters(&mut count, &filter, search);
                count
                    .build_query_scalar::<i64>()
                    .fetch_one(&self.pool)
                    .await?
            }
            None => 0,
        };

        let items = rows
            .iter()
            .map(|row| {
                let name: Option<String> = col(row, "name")?;
                Ok(DeviceListView {
                    id: col(row, "id")?,
                    // NULL names stay empty in the list view — the id fallback
                    // is parse_device_row's policy, not this projection's.
                    name: name.unwrap_or_default(),
                    status: col(row, "status")?,
                    site_id: col(row, "site_id")?,
                    site_name: col(row, "site_name")?,
                    tenant_id: col(row, "tenant_id")?,
                    tenant_name: col(row, "tenant_name")?,
                    role_id: col(row, "role_id")?,
                    role_name: col(row, "role_name")?,
                    device_type_id: col(row, "device_type_id")?,
                    device_type_name: col(row, "device_type_name")?,
                    platform_id: col(row, "platform_id")?,
                    platform_name: col(row, "platform_name")?,
                    rack_id: col(row, "rack_id")?,
                    rack_name: col(row, "rack_name")?,
                    primary_ip4_id: col(row, "primary_ip4_id")?,
                    primary_ip6_id: col(row, "primary_ip6_id")?,
                    serial: col(row, "serial")?,
                    asset_tag: col(row, "asset_tag")?,
                    position: col(row, "position")?,
                    face: col(row, "face")?,
                    airflow: col(row, "airflow")?,
                    cooling_method: col(row, "cooling_method")?,
                    cooling_intake_count: col(row, "cooling_intake_count")?,
                    cooling_outflow_count: col(row, "cooling_outflow_count")?,
                    custom_fields: col(row, "custom_field_data")?,
                })
            })
            .collect::<Result<Vec<DeviceListView>, AppError>>()?;

        Ok((items, total))
    }

    async fn create(
        &self,
        device: &Device,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        self.create_with_secret_intents(device, Vec::new(), primary_ip, ipam, authorize)
            .await
    }

    async fn update(
        &self,
        device: &Device,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        self.update_with_secret_intents(device, Vec::new(), primary_ip, ipam, authorize)
            .await
    }

    async fn delete(
        &self,
        device_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        self.delete_authorized(device_id, authorize).await
    }
}

impl SqlxDeviceRepository {
    /// Start a Device mutation transaction whose policy reads see authority
    /// committed after the caller's lock wait.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        Ok(transaction)
    }

    /// Delete one Device after authorizing the locked existing row. Lock order
    /// matches the shared delete guard: graph, field catalog, then target row.
    async fn delete_authorized(
        &self,
        device_id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation().await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        let preimage = load_device_preimage(&mut transaction, device_id)
            .await?
            .ok_or_else(|| AppError::NotFound("Device not found".into()))?;
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                device_id,
                device_policy_attributes(
                    preimage.site_id,
                    preimage.role_id,
                    preimage.tenant_id,
                    &preimage.status,
                ),
            )
            .await?;
        super::super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            "dcim_device",
            device_id,
        )
        .await?;
        // The guard scans/locks cascade consumers after the first decision;
        // re-authorize the locked preimage immediately before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                device_id,
                device_policy_attributes(
                    preimage.site_id,
                    preimage.role_id,
                    preimage.tenant_id,
                    &preimage.status,
                ),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn update_with_secret_intents(
        &self,
        device: &Device,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        use crate::secrets::application::SecretFieldIntentService;
        use crate::secrets::infrastructure::SqlxSecretRepository;
        use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        let preimage = load_device_preimage(&mut tx, device.id)
            .await?
            .ok_or_else(|| AppError::NotFound("Device not found".into()))?;
        // Reference authority may itself wait; the host decision is taken only
        // after every reference read that precedes the write.
        authorize_new_device_references(&mut tx, authorize, device, Some(&preimage)).await?;
        // The locked preimage authorizes the row as it exists; the effective
        // candidate authorizes where the write would move it.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                device.id,
                device_policy_attributes(
                    preimage.site_id,
                    preimage.role_id,
                    preimage.tenant_id,
                    &preimage.status,
                ),
            )
            .await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                device.id,
                device_policy_attributes(
                    device.site_id,
                    device.role_id,
                    device.tenant_id,
                    device.status.as_deref().unwrap_or("active"),
                ),
            )
            .await?;
        validate_rack_placement_in_tx(&mut tx, device).await?;
        Self::build_update_query(device)?
            .build()
            .execute(&mut *tx)
            .await
            .map_err(crate::errors::classify_sqlx_error_owned)?;
        let primary_ip_receipt = ipam
            .set_primary_ip_for_device_in_transaction(
                &mut tx,
                device.id,
                device.tenant_id,
                primary_ip,
                authorize,
            )
            .await?;
        SecretFieldIntentService::new(std::sync::Arc::new(SqlxSecretRepository::new(
            self.pool.clone(),
        )))
        .apply_intents_in_transaction(&mut tx, inputs)
        .await?;
        // The host write and any trigger/FK/row-lock wait can outlive the first
        // decision; re-derive current authority for both host legs and every
        // attached reference immediately before commit.
        {
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Update,
                    device.id,
                    device_policy_attributes(
                        preimage.site_id,
                        preimage.role_id,
                        preimage.tenant_id,
                        &preimage.status,
                    ),
                )
                .await?;
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Update,
                    device.id,
                    device_policy_attributes(
                        device.site_id,
                        device.role_id,
                        device.tenant_id,
                        device.status.as_deref().unwrap_or("active"),
                    ),
                )
                .await?;
            authorize_new_device_references(&mut tx, authorize, device, Some(&preimage)).await?;
        }
        primary_ip_receipt
            .authorize_created_rows_on(tx.as_mut(), authorize)
            .await?;
        tx.commit().await?;
        Ok(primary_ip_receipt.primary_ip_id())
    }

    pub async fn create_with_secret_intents(
        &self,
        device: &Device,
        inputs: Vec<crate::secrets::application::ApplySecretFieldIntentInput>,
        primary_ip: Option<&str>,
        ipam: &IpamService,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<Uuid>, AppError> {
        use crate::secrets::application::SecretFieldIntentService;
        use crate::secrets::infrastructure::SqlxSecretRepository;
        use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;

        let inputs = SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
        let mut tx = self.begin_mutation().await?;
        lock_field_intent_batch(&mut tx, &inputs).await?;
        authorize_new_device_references(&mut tx, authorize, device, None).await?;
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                device.id,
                device_policy_attributes(
                    device.site_id,
                    device.role_id,
                    device.tenant_id,
                    device.status.as_deref().unwrap_or("active"),
                ),
            )
            .await?;
        validate_rack_placement_in_tx(&mut tx, device).await?;
        sqlx::query(
            r#"
            INSERT INTO dcim_device (
                id,
                custom_field_data,
                name,
                serial,
                asset_tag,
                "position",
                face,
                status,
                vc_position,
                vc_priority,
                comments,
                cluster_id,
                role_id,
                device_type_id,
                platform_id,
                primary_ip4_id,
                primary_ip6_id,
                rack_id,
                site_id,
                tenant_id,
                virtual_chassis_id,
                airflow,
                description,
                config_template_id,
                local_context_data,
                console_port_count,
                console_server_port_count,
                power_port_count,
                power_outlet_count,
                interface_count,
                front_port_count,
                rear_port_count,
                device_bay_count,
                module_bay_count,
                inventory_item_count,
                tags,
                external_id,
                piping_synced_at, cooling_method
            )
            VALUES (
                $1, COALESCE($2, '{}'::jsonb), $3, $4, $5, $6, $7, $8, $9, $10,
                $11, $12, $13, $14, $15, $16, $17, $18, $19, $20,
                $21, $22, $23, $24, $25,
                0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                $26, $27, $28, $29
            )
            "#,
        )
        .bind(device.id)
        .bind(device.custom_fields.clone())
        .bind(&device.name)
        .bind(device.serial.as_deref().unwrap_or(""))
        .bind(device.asset_tag.as_deref())
        .bind(device.position)
        .bind(device.face.as_deref())
        .bind(device.status.as_deref().unwrap_or("active"))
        .bind(device.vc_position)
        .bind(device.vc_priority)
        .bind(device.comments.as_deref().unwrap_or(""))
        .bind(device.cluster_id)
        .bind(
            device
                .role_id
                .ok_or_else(|| AppError::Validation("Device role is required".to_string()))?,
        )
        .bind(
            device
                .device_type_id
                .ok_or_else(|| AppError::Validation("Device type is required".to_string()))?,
        )
        .bind(device.platform_id)
        .bind(device.primary_ip4_id)
        .bind(device.primary_ip6_id)
        .bind(device.rack_id)
        .bind(
            device
                .site_id
                .ok_or_else(|| AppError::Validation("Site is required for device".to_string()))?,
        )
        .bind(device.tenant_id)
        .bind(device.virtual_chassis_id)
        .bind(device.airflow.as_deref())
        .bind(device.description.as_deref().unwrap_or(""))
        .bind(device.config_template_id)
        .bind(device.local_context_data.clone())
        .bind(&device.tags)
        .bind(device.external_id)
        .bind(device.piping_synced_at)
        .bind(&device.cooling_method)
        .execute(&mut *tx)
        .await
        .map_err(crate::errors::classify_sqlx_error_owned)?;
        super::hardware_graph::recount_device_components(&mut tx, &[device.id]).await?;
        let primary_ip_receipt = ipam
            .set_primary_ip_for_device_in_transaction(
                &mut tx,
                device.id,
                device.tenant_id,
                primary_ip,
                authorize,
            )
            .await?;
        SecretFieldIntentService::new(std::sync::Arc::new(SqlxSecretRepository::new(
            self.pool.clone(),
        )))
        .apply_intents_in_transaction(&mut tx, inputs)
        .await?;
        // The host write and any trigger/FK/row-lock wait can outlive the first
        // decision; re-derive current authority for both host legs and every
        // attached reference immediately before commit.
        {
            authorize
                .authorize(
                    tx.as_mut(),
                    Action::Create,
                    device.id,
                    device_policy_attributes(
                        device.site_id,
                        device.role_id,
                        device.tenant_id,
                        device.status.as_deref().unwrap_or("active"),
                    ),
                )
                .await?;
            authorize_new_device_references(&mut tx, authorize, device, None).await?;
        }
        primary_ip_receipt
            .authorize_created_rows_on(tx.as_mut(), authorize)
            .await?;
        tx.commit().await?;
        Ok(primary_ip_receipt.primary_ip_id())
    }
}

/// Append the `WHERE` clause for [`DeviceRepository::list_hydrated`] to `builder`.
///
/// No-op when no facet, search term, or visibility predicate is active.
fn push_device_list_filters(
    builder: &mut QueryBuilder<Postgres>,
    filter: &DeviceFilter,
    search: Option<&str>,
) {
    let has_visibility = filter
        .visibility
        .as_ref()
        .is_some_and(|predicate| !predicate.is_always());
    let has_filter = filter.ids.is_some()
        || !filter.tenant_id.is_empty()
        || !filter.site_id.is_empty()
        || filter.region_id.is_some()
        || !filter.role_id.is_empty()
        || !filter.device_type_id.is_empty()
        || !filter.platform_id.is_empty()
        || !filter.cluster_id.is_empty()
        || !filter.rack_id.is_empty()
        || !filter.location_id.is_empty()
        || !filter.status.is_empty()
        || !filter.custom_fields.is_empty()
        || search.is_some()
        || has_visibility;
    if !has_filter {
        return;
    }

    builder.push(" WHERE ");
    let mut where_state = WhereState::after_where();
    push_id_filter(builder, &mut where_state, "d.id", filter.ids.as_deref());
    push_uuid_in(builder, &mut where_state, "d.tenant_id", &filter.tenant_id);
    push_uuid_in(builder, &mut where_state, "d.site_id", &filter.site_id);
    if let Some(region_id) = filter.region_id {
        where_state.and(builder);
        builder.push("d.site_id IN (SELECT id FROM dcim_site WHERE region_id = ");
        builder.push_bind(region_id);
        builder.push(")");
    }
    push_uuid_in(builder, &mut where_state, "d.role_id", &filter.role_id);
    push_uuid_in(
        builder,
        &mut where_state,
        "d.device_type_id",
        &filter.device_type_id,
    );
    push_uuid_in(
        builder,
        &mut where_state,
        "d.platform_id",
        &filter.platform_id,
    );
    push_uuid_in(
        builder,
        &mut where_state,
        "d.cluster_id",
        &filter.cluster_id,
    );
    push_uuid_in(builder, &mut where_state, "d.rack_id", &filter.rack_id);
    push_uuid_in(
        builder,
        &mut where_state,
        "d.location_id",
        &filter.location_id,
    );
    push_string_in(builder, &mut where_state, "d.status", &filter.status);
    push_custom_field_filters(
        builder,
        &mut where_state,
        "d.custom_field_data",
        "d.id",
        &filter.custom_fields,
        |builder| push_field_visibility(builder, filter),
    );
    if let Some(search_term) = search {
        where_state.and(builder);
        builder.push("d.name ILIKE ");
        builder.push_bind(search_term.to_owned());
    }
    // Row-level visibility predicate. `COUNT(*) OVER()` above
    // sees this WHERE, so total stays consistent with the returned rows.
    if has_visibility && let Some(predicate) = filter.visibility.as_ref() {
        where_state.and(builder);
        push_visibility_expr(builder, predicate, &DEVICE_VISIBILITY_COLUMNS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_sql_preserves_collected_facts_and_updates_payload_fields() {
        let update = Device {
            id: Uuid::from_u128(1),
            name: "renamed-device".to_string(),
            site_id: Some(Uuid::from_u128(2)),
            role_id: Some(Uuid::from_u128(3)),
            device_type_id: Some(Uuid::from_u128(4)),
            ..Device::default()
        };

        let builder = SqlxDeviceRepository::build_update_query(&update).expect("build update");
        let sql = builder.sql();
        let sql = sql.as_str();

        for payload_column in [
            "name = ",
            "site_id = ",
            "tenant_id = ",
            "role_id = ",
            "device_type_id = ",
            "status = ",
            "platform_id = ",
            "rack_id = ",
            "serial = ",
            "asset_tag = ",
            "\"position\" = ",
            "face = ",
            "airflow = ",
            "description = ",
            "comments = ",
            "local_context_data = ",
            "custom_field_data = COALESCE(",
        ] {
            assert!(
                sql.contains(payload_column),
                "missing payload assignment `{payload_column}`: {sql}"
            );
        }
        for collected_fact in [
            "primary_ip4_id = ",
            "primary_ip6_id = ",
            "cluster_id = ",
            "virtual_chassis_id = ",
            "vc_position = ",
            "vc_priority = ",
            "config_template_id = ",
            "tags = ",
            "external_id = ",
            "piping_synced_at = ",
        ] {
            assert!(
                !sql.contains(collected_fact),
                "collected fact produced assignment `{collected_fact}`: {sql}"
            );
        }
        assert!(
            !sql.contains("renamed-device"),
            "values must stay bound: {sql}"
        );
    }

    #[test]
    fn rack_placement_validator_rejects_out_of_bounds_missing_face_and_collisions() {
        let peers = vec![
            RackPlacementPeer {
                name: "full-depth-srv".to_string(),
                position: 10.0,
                face: Some("front".to_string()),
                u_height: 2.0,
                is_full_depth: true,
            },
            RackPlacementPeer {
                name: "half-depth-sw".to_string(),
                position: 20.0,
                face: Some("front".to_string()),
                u_height: 1.0,
                is_full_depth: false,
            },
        ];

        // Out of bounds (U42 with 2U exceeds 42U rack).
        let oob = check_rack_placement(
            42,
            1,
            &RackPlacementCandidate {
                position: 42.0,
                face: Some("front"),
                u_height: 2.0,
                is_full_depth: true,
            },
            &peers,
        );
        assert!(matches!(oob, Err(AppError::Validation(_))));

        // Missing face when positioned.
        let missing_face = check_rack_placement(
            42,
            1,
            &RackPlacementCandidate {
                position: 5.0,
                face: None,
                u_height: 1.0,
                is_full_depth: true,
            },
            &peers,
        );
        assert!(matches!(missing_face, Err(AppError::Validation(_))));

        // Full-depth opposite face collision (rear U11 collides with front full-depth U10..U11).
        let full_depth_conflict = check_rack_placement(
            42,
            1,
            &RackPlacementCandidate {
                position: 11.0,
                face: Some("rear"),
                u_height: 1.0,
                is_full_depth: false,
            },
            &peers,
        );
        assert!(matches!(full_depth_conflict, Err(AppError::Conflict(_))));

        // Same-face collision on half-depth U20.
        let same_face_conflict = check_rack_placement(
            42,
            1,
            &RackPlacementCandidate {
                position: 20.0,
                face: Some("front"),
                u_height: 1.0,
                is_full_depth: false,
            },
            &peers,
        );
        assert!(matches!(same_face_conflict, Err(AppError::Conflict(_))));

        // Half-depth rear opposite half-depth front at U20 is allowed.
        assert!(
            check_rack_placement(
                42,
                1,
                &RackPlacementCandidate {
                    position: 20.0,
                    face: Some("rear"),
                    u_height: 1.0,
                    is_full_depth: false,
                },
                &peers,
            )
            .is_ok()
        );
    }
}
