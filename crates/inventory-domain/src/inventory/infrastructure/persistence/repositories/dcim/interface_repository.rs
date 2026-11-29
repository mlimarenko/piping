use serde_json::{Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

use super::super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::{
    closed_reference_projection, current_reference_read,
};
use crate::inventory::domain::content_type;
use crate::inventory::domain::native::dataflow::{DataflowEndpoint, EndpointType};
use crate::inventory::domain::{InterfaceNetworking, InterfaceNetworkingPatch};

use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, push_order_by, push_search_ilike, push_string_in,
    push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};

/// The canonical content type of a device-interface row.
pub const INTERFACE_CONTENT_TYPE: &str = "dcim.interface";

/// The host class whose `name` the row label hydrates. A Device is also a
/// connection target, so its label decision is the typed Inventory predicate
/// ANDed with the `Read × CONNECTION_TARGET` ceiling the host lists compile.
pub const INTERFACE_DEVICE_CONTENT_TYPE: &str = "dcim.device";

const INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE: &str = "ipam.vlantranslationpolicy";
const INTERFACE_WIRELESS_LINK_CONTENT_TYPE: &str = "wireless.wirelesslink";
const INTERFACE_WIRELESS_LAN_CONTENT_TYPE: &str = "wireless.wirelesslan";

/// The row predicate of `dcim.interface`. The class is a registered coarse
/// public type: the registry declares no attribute keys, so only the identity
/// and the discriminator are representable. A stored constraint naming another
/// facet is unrepresentable by this projection and compiles to "no row" at the
/// route boundary, never to an invented column.
const INTERFACE_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "iface.id",
    object_type: "'dcim.interface'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The Device label projection. A host is also a connection target, so this
/// renders the combined Device `Read × Inventory` + `Read × CONNECTION_TARGET`
/// predicate the host lists apply, against the real `dcim_device` columns.
const INTERFACE_DEVICE_LABEL_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "device.id",
    object_type: "'dcim.device'",
    role_id: "device.role_id",
    site_id: "device.site_id",
    region_id: "(SELECT region_site.region_id FROM dcim_site region_site WHERE region_site.id = device.site_id)",
    tenant_id: "device.tenant_id",
    platform_id: "device.platform_id",
    cluster_id: "device.cluster_id",
    status: "device.status",
    inventory_attributes: None,
};

fn interface_policy_attributes() -> Value {
    json!({"object_type": INTERFACE_CONTENT_TYPE})
}

pub const INTERFACE_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "wireless_link_id",
        "iface.wireless_link_id",
        "wireless_link_id",
        "iface.wireless_link_id",
        "wireless_links",
        "inventory.resources.fields.wireless_link_id",
    ),
    ListColumn::fk_filter(
        "wireless_lans",
        "ARRAY(SELECT wirelesslan_id FROM dcim_interface_wirelesslans WHERE interface_id = iface.id ORDER BY wirelesslan_id)",
        "wireless_lans",
        "wirelesslan_id",
        "wireless_lans",
        "inventory.resources.fields.wireless_lans",
    ),
    ListColumn::fk_filter(
        "device_id",
        "device_id",
        "device_id",
        "device_id",
        "devices",
        "inventory.interfaces.columns.device",
    ),
    ListColumn::sortable("name", "iface.name", "inventory.interfaces.columns.name"),
    ListColumn::sortable("label", "label", "inventory.interfaces.columns.label"),
    ListColumn::sortable("mtu", "mtu", "inventory.resources.fields.mtu"),
    ListColumn::enum_filter("mode", "mode", "mode", "inventory.resources.fields.mode"),
    ListColumn::sortable("speed", "speed", "inventory.resources.fields.speed"),
    ListColumn::enum_filter(
        "duplex",
        "duplex",
        "duplex",
        "inventory.resources.fields.duplex",
    ),
    ListColumn::enum_filter(
        "poe_mode",
        "poe_mode",
        "poe_mode",
        "inventory.resources.fields.poeMode",
    ),
    ListColumn::enum_filter(
        "poe_type",
        "poe_type",
        "poe_type",
        "inventory.resources.fields.poeType",
    ),
    ListColumn::enum_filter(
        "rf_role",
        "rf_role",
        "rf_role",
        "inventory.resources.fields.rfRole",
    ),
    ListColumn::sortable(
        "rf_channel",
        "rf_channel",
        "inventory.resources.fields.rfChannel",
    ),
    ListColumn::sortable(
        "rf_channel_frequency",
        "rf_channel_frequency",
        "inventory.resources.fields.rfChannelFrequency",
    ),
    ListColumn::sortable(
        "rf_channel_width",
        "rf_channel_width",
        "inventory.resources.fields.rfChannelWidth",
    ),
    ListColumn::sortable("tx_power", "tx_power", "inventory.resources.fields.txPower"),
    ListColumn::sortable("wwn", "wwn", "inventory.resources.fields.wwn"),
    ListColumn::sortable(
        "channel_id",
        "channel_id",
        "inventory.resources.fields.channelId",
    ),
    ListColumn::sortable(
        "channels",
        "channels",
        "inventory.resources.fields.channels",
    ),
    ListColumn::sortable(
        "cable_connector",
        "cable_connector",
        "inventory.resources.fields.cableConnector",
    ),
    ListColumn::enum_filter(
        "cable_end",
        "cable_end",
        "cable_end",
        "inventory.resources.fields.cableEnd",
    ),
    ListColumn::sortable(
        "cable_positions",
        "cable_positions",
        "inventory.resources.fields.cablePositions",
    ),
    ListColumn::sortable(
        "description",
        "iface.description",
        "inventory.interfaces.columns.description",
    ),
    ListColumn::enum_filter("type", "type", "type", "inventory.interfaces.columns.type"),
    ListColumn::enum_filter(
        "enabled",
        "enabled",
        "enabled::text",
        "inventory.interfaces.columns.enabled",
    ),
    ListColumn::enum_filter(
        "mgmt_only",
        "mgmt_only",
        "mgmt_only::text",
        "inventory.interfaces.columns.mgmtOnly",
    ),
];

/// Persisted interface and its canonical networking attributes.
#[derive(Debug, Clone)]
pub struct InterfaceRecord {
    pub collected_presence: Option<crate::inventory::domain::collected_presence::CollectedPresence>,
    pub networking: InterfaceNetworking,
    pub id: Uuid,
    pub device_id: Option<Uuid>,
    pub device_name: Option<String>,
    pub name: String,
    pub label: String,
    pub description: String,
    pub type_: String,
    pub enabled: bool,
    pub mgmt_only: bool,
    pub wireless_link_id: Option<Uuid>,
    pub wireless_lans: Vec<Uuid>,
}

/// Input for creating an interface.
#[derive(Debug, Clone)]
pub struct NewInterface {
    pub networking: InterfaceNetworking,
    pub id: Uuid,
    pub device_id: Uuid,
    pub name: String,
    pub type_: String,
    pub label: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub mgmt_only: Option<bool>,
    pub wireless_link_id: Option<Uuid>,
    pub wireless_lans: Vec<Uuid>,
}

/// Fields that may be updated on an existing `dcim_interface` row.
#[derive(Debug, Clone)]
pub struct UpdateInterface {
    pub networking: InterfaceNetworkingPatch,
    pub name: Option<String>,
    pub type_: Option<String>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub mgmt_only: Option<bool>,
    pub wireless_link_id: Option<Option<Uuid>>,
    pub wireless_lans: Option<Vec<Uuid>>,
}

/// Multi-value filters for listing `dcim_interface` rows.
#[derive(Debug, Clone, Default)]
pub struct InterfaceListFilter {
    pub wireless_link_id: Vec<Uuid>,
    pub wireless_lans: Vec<Uuid>,
    /// Keys are checked against INTERFACE_COLUMNS before SQL composition.
    pub networking: Vec<(&'static str, Vec<String>)>,
    pub search: Option<String>,
    pub device_id: Vec<Uuid>,
    pub type_: Vec<String>,
    pub enabled: Vec<String>,
    pub mgmt_only: Vec<String>,
    /// The caller's typed Inventory row predicate. Applied by the page query,
    /// the total and the empty-page count fallback, before pagination, so a
    /// total never counts a hidden row.
    pub visibility: Option<VisibilityPredicate>,
    /// The Device label scope of this page: Device `Read × Inventory` ANDed with
    /// the `Read × CONNECTION_TARGET` ceiling. `None` admits every label, a
    /// `Never` withholds every label while leaving the row and `device_id`.
    pub device_label: Option<VisibilityPredicate>,
}

impl InterfaceListFilter {
    fn has_row_filter(&self) -> bool {
        self.visibility.is_some()
            || self.networking.iter().any(|(_, values)| !values.is_empty())
            || self.search.is_some()
            || !self.wireless_link_id.is_empty()
            || !self.wireless_lans.is_empty()
            || !self.device_id.is_empty()
            || !self.type_.is_empty()
            || !self.enabled.is_empty()
            || !self.mgmt_only.is_empty()
    }
}

/// Result of a bulk-create operation.
#[derive(Debug, Clone)]
pub struct BulkInterfaceResult {
    pub created: Vec<InterfaceRecord>,
    pub errors: Vec<String>,
}

#[expect(
    async_fn_in_trait,
    reason = "native async trait methods are retained for this domain port; callers do not require an implementation-independent Send bound on the returned future"
)]
pub trait InterfaceRepository: Send + Sync {
    /// The raw persisted row, without a policy decision. This is internal
    /// persistence for association resolution (an association target is decided
    /// by its own enforcement site); it is not a public read path. The public
    /// detail read is [`Self::get_visible_by_id`].
    async fn get_by_id(&self, id: Uuid) -> Result<Option<InterfaceRecord>, AppError>;
    /// The one public detail read: the caller's typed Inventory row predicate
    /// decides the row and the Device label is decided under its own scope.
    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
        device_label: Option<&VisibilityPredicate>,
    ) -> Result<Option<InterfaceRecord>, AppError>;
    async fn list(
        &self,
        filter: InterfaceListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<InterfaceRecord>, i64), AppError>;
    async fn create(
        &self,
        new_interface: &NewInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InterfaceRecord, AppError>;
    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InterfaceRecord>, AppError>;
    async fn bulk_create(
        &self,
        items: &[NewInterface],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkInterfaceResult, AppError>;
    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError>;
}

/// Columns of one interface row. The Device label is projected by its own
/// predicate so a Device the caller may not read contributes `NULL` while the
/// structural `device_id` and the interface row itself stay visible.
const INTERFACE_SELECT_HEAD: &str = r#"
            SELECT CASE WHEN presence.field_key IS NULL THEN NULL ELSE jsonb_build_object('state', CASE WHEN presence.absent THEN 'absent' ELSE 'present' END, 'source_kind', presence.source_kind, 'source_id', presence.source_id, 'observed_at', presence.observed_at) END AS collected_presence, to_jsonb(iface) || jsonb_build_object('speed', iface.speed::text) AS networking, iface.id,
                   iface.device_id,
                   CASE WHEN "#;

const INTERFACE_SELECT_MIDDLE: &str = r#"
                   THEN device.name END AS device_name,
                   iface.name,
                   iface.label,
                   iface.description,
                   iface.type,
                   iface.enabled,
                   iface.mgmt_only,
                   iface.wireless_link_id,
                   ARRAY(SELECT wirelesslan_id FROM dcim_interface_wirelesslans WHERE interface_id = iface.id ORDER BY wirelesslan_id) AS wireless_lans
            "#;

const INTERFACE_SELECT_FROM: &str = r#"
            FROM dcim_interface iface
            LEFT JOIN dcim_device device ON device.id = iface.device_id
            LEFT JOIN inventory_collected_field presence ON presence.inventory_kind = 'device' AND presence.inventory_id = iface.device_id AND presence.field_key = 'interface.' || iface.id::text || '.presence'
            "#;

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. The canonical registry names the table and the declared attribute
/// keys, so only the closed projection reaches the evaluator.
async fn authorize_interface_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    token: &'static str,
    field: &str,
    id: Uuid,
) -> Result<Value, AppError> {
    let definition = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal(format!("unregistered interface reference {token}")))?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let row = row.ok_or_else(|| AppError::Validation(format!("{field} does not exist")))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            id,
            closed_reference_projection(token, &row)?,
        )
        .await?;
    Ok(row)
}

/// Authorize a newly attached Device: its persisted Inventory row and, because a
/// Device is a connection target, the canonical typed host ceiling.
async fn authorize_interface_device(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    device_id: Uuid,
) -> Result<(), AppError> {
    authorize_interface_reference(
        transaction,
        authorize,
        INTERFACE_DEVICE_CONTENT_TYPE,
        "device_id",
        device_id,
    )
    .await?;
    authorize
        .authorize_connection_target(
            transaction.as_mut(),
            Action::Read,
            DataflowEndpoint {
                object_type: EndpointType::Device,
                object_id: device_id,
            },
        )
        .await
}

/// The CURRENT Device label of one stored interface on the writer's own
/// connection, after the final replay. Only a refusal or an absent row withholds
/// the label; every other failure propagates. The structural `device_id` and an
/// otherwise allowed mutation survive.
async fn stored_device_label(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    device_id: Option<Uuid>,
) -> Result<Option<String>, AppError> {
    let Some(device_id) = device_id else {
        return Ok(None);
    };
    let Some(row) = current_reference_read(
        transaction.as_mut(),
        authorize,
        INTERFACE_DEVICE_CONTENT_TYPE,
        device_id,
    )
    .await?
    else {
        return Ok(None);
    };
    match authorize
        .authorize_connection_target(
            transaction.as_mut(),
            Action::Read,
            DataflowEndpoint {
                object_type: EndpointType::Device,
                object_id: device_id,
            },
        )
        .await
    {
        Ok(()) => {}
        Err(AppError::Forbidden(_)) => return Ok(None),
        Err(error) => return Err(error),
    }
    Ok(row["name"].as_str().map(str::to_owned))
}

#[derive(Clone)]
pub struct SqlxInterfaceRepository {
    pool: PgPool,
}

impl SqlxInterfaceRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// The canonical native write transaction: READ COMMITTED and the shared
    /// membership → hardware-graph → field-catalog lock order every native
    /// Inventory writer takes.
    async fn begin_mutation(&self) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::super::write_transaction::begin(&self.pool).await?;
        super::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        crate::custom_fields::infrastructure::persistence::repositories::custom_field_definition_repository::lock_field_catalog_for_usage(&mut transaction).await?;
        Ok(transaction)
    }

    /// The one row projection. The Device label is the only value a second scope
    /// decides: a hidden Device yields `NULL` while `device_id` and the row stay.
    fn push_projection(
        builder: &mut QueryBuilder<Postgres>,
        device_label: Option<&VisibilityPredicate>,
        with_total: bool,
    ) {
        builder.push(INTERFACE_SELECT_HEAD);
        match device_label {
            Some(predicate) => push_visibility_expr(
                builder,
                predicate,
                &INTERFACE_DEVICE_LABEL_VISIBILITY_COLUMNS,
            ),
            None => {
                builder.push("TRUE");
            }
        }
        builder.push(INTERFACE_SELECT_MIDDLE);
        if with_total {
            builder.push(", COUNT(*) OVER() AS total_count\n            ");
        }
        builder.push(INTERFACE_SELECT_FROM);
    }

    /// Load one row under the caller's scopes. `visibility` is the typed Inventory
    /// row predicate; `device_label` is the Device label scope.
    async fn load(
        connection: &mut PgConnection,
        id: Uuid,
        visibility: Option<&VisibilityPredicate>,
        device_label: Option<&VisibilityPredicate>,
    ) -> Result<Option<InterfaceRecord>, AppError> {
        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, device_label, false);
        builder.push(" WHERE iface.id = ").push_bind(id);
        if let Some(predicate) = visibility {
            builder.push(" AND ");
            push_visibility_expr(&mut builder, predicate, &INTERFACE_VISIBILITY_COLUMNS);
        }
        let row = builder
            .build()
            .fetch_optional(&mut *connection)
            .await
            .map_err(|e| AppError::Database(format!("Failed to load interface: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// Lock the persisted row the payload replaces. The locked preimage is the
    /// only authority for which references the request actually changes.
    async fn lock_preimage(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
    ) -> Result<Option<InterfaceRecord>, AppError> {
        let row = sqlx::query(
            r#"
            SELECT iface.*,
                   CASE WHEN presence.field_key IS NULL THEN NULL ELSE jsonb_build_object('state', CASE WHEN presence.absent THEN 'absent' ELSE 'present' END, 'source_kind', presence.source_kind, 'source_id', presence.source_id, 'observed_at', presence.observed_at) END AS collected_presence,
                   to_jsonb(iface) || jsonb_build_object('speed', iface.speed::text) AS networking,
                   NULL::text AS device_name,
                   ARRAY[]::uuid[] AS wireless_lans
            FROM dcim_interface iface
            LEFT JOIN inventory_collected_field presence ON presence.inventory_kind = 'device' AND presence.inventory_id = iface.device_id AND presence.field_key = 'interface.' || iface.id::text || '.presence'
            WHERE iface.id = $1
            FOR UPDATE OF iface
            "#,
        )
        .bind(id)
        .fetch_optional(&mut **transaction)
        .await
        .map_err(|e| AppError::Database(format!("Failed to lock interface: {}", e)))?;
        row.map(|row| Self::parse_row(&row)).transpose()
    }

    /// The post-mutation read-back on the writer's own transaction: the stored row
    /// plus the CURRENT Device label decision. No preflight scope is restated and
    /// no row predicate is claimed — the mutation decision is the writer's
    /// authority.
    async fn stored_row(
        transaction: &mut Transaction<'_, Postgres>,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InterfaceRecord>, AppError> {
        let Some(mut record) = Self::load(transaction.as_mut(), id, None, None).await? else {
            return Ok(None);
        };
        record.device_name = stored_device_label(transaction, authorize, record.device_id).await?;
        Ok(Some(record))
    }

    async fn write_wireless_associations(
        connection: &mut PgConnection,
        id: Uuid,
        interface_type: &str,
        wireless_link_id: Option<Uuid>,
        wireless_lans: &[Uuid],
        replace_wireless_lans: bool,
    ) -> Result<(), AppError> {
        if (wireless_link_id.is_some() || !wireless_lans.is_empty())
            && !crate::inventory::domain::wireless::is_wireless_interface(interface_type)
        {
            return Err(AppError::Validation(
                "Wireless associations require a wireless interface type".into(),
            ));
        }
        let actual_links: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM wireless_wirelesslink WHERE interface_a_id = $1 OR interface_b_id = $1 ORDER BY id")
            .bind(id).fetch_all(&mut *connection).await?;
        if wireless_link_id.is_some_and(|link| !actual_links.contains(&link))
            || (wireless_link_id.is_none() && !actual_links.is_empty())
        {
            return Err(AppError::Validation("wireless_link_id must match the link endpoint; edit WirelessLink to change or remove the association".into()));
        }
        let unique: std::collections::HashSet<_> = wireless_lans.iter().collect();
        if unique.len() != wireless_lans.len() {
            return Err(AppError::Validation(
                "wireless_lans contains duplicate LAN IDs".into(),
            ));
        }
        sqlx::query("UPDATE dcim_interface SET wireless_link_id = $2 WHERE id = $1")
            .bind(id)
            .bind(wireless_link_id)
            .execute(&mut *connection)
            .await?;
        // Retained memberships are validation inputs, not replacement requests.
        if replace_wireless_lans {
            sqlx::query("DELETE FROM dcim_interface_wirelesslans WHERE interface_id = $1")
                .bind(id)
                .execute(&mut *connection)
                .await?;
            for lan in wireless_lans {
                sqlx::query("INSERT INTO dcim_interface_wirelesslans (id, interface_id, wirelesslan_id) VALUES ($1, $2, $3)")
                    .bind(Uuid::now_v7()).bind(id).bind(lan).execute(&mut *connection).await?;
            }
        }
        Ok(())
    }

    fn parse_row(row: &PgRow) -> Result<InterfaceRecord, AppError> {
        Ok(InterfaceRecord {
            collected_presence: crate::shared::row::col::<
                Option<
                    sqlx::types::Json<
                        crate::inventory::domain::collected_presence::CollectedPresence,
                    >,
                >,
            >(row, "collected_presence")?
            .map(|value| value.0),
            networking: serde_json::from_value(row.try_get("networking").map_err(|e| {
                AppError::Database(format!("Failed to read interface networking: {e}"))
            })?)
            .map_err(|e| {
                AppError::Database(format!("Failed to decode interface networking: {e}"))
            })?,
            id: row
                .try_get("id")
                .map_err(|e| AppError::Database(format!("Failed to read interface id: {}", e)))?,
            device_id: row.try_get("device_id").ok(),
            device_name: row.try_get("device_name").ok(),
            name: row
                .try_get("name")
                .map_err(|e| AppError::Database(format!("Failed to read interface name: {}", e)))?,
            label: row.try_get("label").map_err(|e| {
                AppError::Database(format!("Failed to read interface label: {}", e))
            })?,
            description: row.try_get("description").map_err(|e| {
                AppError::Database(format!("Failed to read interface description: {}", e))
            })?,
            type_: row
                .try_get("type")
                .map_err(|e| AppError::Database(format!("Failed to read interface type: {}", e)))?,
            enabled: row.try_get("enabled").map_err(|e| {
                AppError::Database(format!("Failed to read interface enabled: {}", e))
            })?,
            mgmt_only: row.try_get("mgmt_only").map_err(|e| {
                AppError::Database(format!("Failed to read interface mgmt_only: {}", e))
            })?,
            wireless_link_id: crate::shared::row::col(row, "wireless_link_id")?,
            wireless_lans: crate::shared::row::col(row, "wireless_lans")?,
        })
    }

    fn filter_sql(param: &str, kind: FilterKind) -> Option<&'static str> {
        INTERFACE_COLUMNS.iter().find_map(|column| {
            let filter = column.filter?;
            (filter.param == param && filter.kind == kind).then_some(filter.sql)
        })
    }

    fn push_list_filters(builder: &mut QueryBuilder<Postgres>, filter: &InterfaceListFilter) {
        if !filter.has_row_filter() {
            return;
        }

        builder.push(" WHERE ");
        let mut where_state = WhereState::after_where();
        if let Some(visibility) = &filter.visibility {
            where_state.and(builder);
            push_visibility_expr(builder, visibility, &INTERFACE_VISIBILITY_COLUMNS);
        }
        if let Some(sql) = Self::filter_sql("wireless_link_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.wireless_link_id);
        }
        if !filter.wireless_lans.is_empty() {
            where_state.and(builder);
            builder.push("EXISTS (SELECT 1 FROM dcim_interface_wirelesslans WHERE interface_id = iface.id AND ");
            push_uuid_in(
                builder,
                &mut WhereState::after_where(),
                "wirelesslan_id",
                &filter.wireless_lans,
            );
            builder.push(")");
        }
        for (param, values) in &filter.networking {
            if let Some(sql) = Self::filter_sql(param, FilterKind::String) {
                push_string_in(builder, &mut where_state, sql, values);
            }
        }
        push_search_ilike(
            builder,
            &mut where_state,
            &[
                "iface.name",
                "iface.label",
                "iface.description",
                "iface.type",
            ],
            filter.search.as_deref(),
        );

        if let Some(sql) = Self::filter_sql("device_id", FilterKind::Uuid) {
            push_uuid_in(builder, &mut where_state, sql, &filter.device_id);
        }
        if let Some(sql) = Self::filter_sql("type", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.type_);
        }
        if let Some(sql) = Self::filter_sql("enabled", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.enabled);
        }
        if let Some(sql) = Self::filter_sql("mgmt_only", FilterKind::String) {
            push_string_in(builder, &mut where_state, sql, &filter.mgmt_only);
        }
    }

    async fn count_filtered(&self, filter: &InterfaceListFilter) -> Result<i64, AppError> {
        let mut builder =
            QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM dcim_interface iface");
        Self::push_list_filters(&mut builder, filter);
        builder
            .build_query_scalar::<i64>()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to count interfaces: {}", e)))
    }
}

impl InterfaceRepository for SqlxInterfaceRepository {
    async fn get_by_id(&self, id: Uuid) -> Result<Option<InterfaceRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(&mut connection, id, None, None).await
    }

    async fn get_visible_by_id(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
        device_label: Option<&VisibilityPredicate>,
    ) -> Result<Option<InterfaceRecord>, AppError> {
        let mut connection = self.pool.acquire().await?;
        Self::load(
            &mut connection,
            id,
            (!visibility.is_always()).then_some(visibility),
            device_label,
        )
        .await
    }

    async fn list(
        &self,
        filter: InterfaceListFilter,
        limit: Option<u32>,
        offset: Option<u32>,
        sort: Option<SortSpec>,
    ) -> Result<(Vec<InterfaceRecord>, i64), AppError> {
        let limit = clamp_limit(limit) as i64;
        let offset = clamp_offset(offset) as i64;

        let mut builder = QueryBuilder::<Postgres>::new("");
        Self::push_projection(&mut builder, filter.device_label.as_ref(), true);
        Self::push_list_filters(&mut builder, &filter);
        push_order_by(&mut builder, INTERFACE_COLUMNS, sort.as_ref(), "iface.name");
        builder.push(", iface.id");
        builder.push(" LIMIT ");
        builder.push_bind(limit);
        builder.push(" OFFSET ");
        builder.push_bind(offset);

        let rows = builder
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| AppError::Database(format!("Failed to list interfaces: {}", e)))?;

        let total = rows
            .first()
            .map(|row| row.try_get::<i64, _>("total_count"))
            .transpose()
            .map_err(|e| {
                AppError::Database(format!("Failed to read interface total_count: {}", e))
            })?;
        let total = match total {
            Some(total) => total,
            None => self.count_filtered(&filter).await?,
        };
        let items = rows
            .iter()
            .map(Self::parse_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((items, total))
    }

    async fn create(
        &self,
        new_interface: &NewInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<InterfaceRecord, AppError> {
        new_interface.networking.validate()?;
        let label = new_interface.label.clone().unwrap_or_default();
        let description = new_interface.description.clone().unwrap_or_default();
        let enabled = new_interface.enabled.unwrap_or(true);
        let mgmt_only = new_interface.mgmt_only.unwrap_or(false);
        // The transaction keeps the source graph observation before any
        // component/FK row locks; bulk_create delegates here, so each item's
        // transaction has this intent.
        let mut tx = self.begin_mutation().await?;

        // The object decision precedes every reference and data-dependent guard,
        // so an unauthorized caller cannot probe a reference or a conflict.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                new_interface.id,
                interface_policy_attributes(),
            )
            .await?;
        // A create has no preimage: every reference is newly attached.
        authorize_interface_device(&mut tx, authorize, new_interface.device_id).await?;
        if let Some(policy_id) = new_interface.networking.vlan_translation_policy_id {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "networking.vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }
        if let Some(link_id) = new_interface.wireless_link_id {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LINK_CONTENT_TYPE,
                "wireless_link_id",
                link_id,
            )
            .await?;
        }
        for lan_id in &new_interface.wireless_lans {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LAN_CONTENT_TYPE,
                "wireless_lans",
                *lan_id,
            )
            .await?;
        }

        sqlx::query(
            r#"
            INSERT INTO dcim_interface (
                id,
                custom_field_data,
                name,
                label,
                description,
                mark_connected,
                enabled,
                _name,
                type,
                mgmt_only,
                device_id,
                mtu, mode, speed, duplex, poe_mode, poe_type, rf_role, rf_channel,
                rf_channel_frequency, rf_channel_width, tx_power, wwn, channel_id,
                channels, cable_connector, cable_end, cable_positions, vlan_translation_policy_id
            )
            SELECT $1, '{}'::jsonb, $2, $3, $4, false, $5, $2, $6, $7, $8,
                n.mtu, n.mode, n.speed, n.duplex, n.poe_mode, n.poe_type, n.rf_role, n.rf_channel,
                n.rf_channel_frequency, n.rf_channel_width, n.tx_power, n.wwn, n.channel_id,
                n.channels, n.cable_connector, n.cable_end, n.cable_positions, n.vlan_translation_policy_id
            FROM jsonb_populate_record(NULL::dcim_interface, $9) n
            "#,
        )
        .bind(new_interface.id)
        .bind(&new_interface.name)
        .bind(&label)
        .bind(&description)
        .bind(enabled)
        .bind(&new_interface.type_)
        .bind(mgmt_only)
        .bind(new_interface.device_id)
        .bind(sqlx::types::Json(&new_interface.networking))
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to create interface: {}", e)))?;

        Self::write_wireless_associations(
            &mut tx,
            new_interface.id,
            &new_interface.type_,
            new_interface.wireless_link_id,
            &new_interface.wireless_lans,
            true,
        )
        .await?;

        // The insert and its FK/association waits can outlive the first
        // decisions; replay the stored identity, the Device and every attached
        // reference before commit.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Create,
                new_interface.id,
                interface_policy_attributes(),
            )
            .await?;
        authorize_interface_device(&mut tx, authorize, new_interface.device_id).await?;
        if let Some(policy_id) = new_interface.networking.vlan_translation_policy_id {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "networking.vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }
        if let Some(link_id) = new_interface.wireless_link_id {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LINK_CONTENT_TYPE,
                "wireless_link_id",
                link_id,
            )
            .await?;
        }
        for lan_id in &new_interface.wireless_lans {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LAN_CONTENT_TYPE,
                "wireless_lans",
                *lan_id,
            )
            .await?;
        }

        let record = Self::stored_row(&mut tx, new_interface.id, authorize)
            .await?
            .ok_or_else(|| AppError::Database("Created interface disappeared".to_string()))?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn update(
        &self,
        id: Uuid,
        changes: &UpdateInterface,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<Option<InterfaceRecord>, AppError> {
        // Even an endpoint on an omitted side can move onto a selected side.
        // Serialize before reading/locking it, not after deciding from a snapshot
        // whether its current cable association appears relevant.
        let mut tx = self.begin_mutation().await?;
        let Some(mut existing) = Self::lock_preimage(&mut tx, id).await? else {
            return Ok(None);
        };
        // The object decision is taken on the locked row before any
        // stored-state-dependent guard. Update needs its own action only.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                id,
                interface_policy_attributes(),
            )
            .await?;
        // A locking statement keeps its old M2M snapshot after a lock wait.
        // Read memberships separately once the Interface row lock is held.
        existing.wireless_lans = sqlx::query_scalar(
            "SELECT wirelesslan_id FROM dcim_interface_wirelesslans WHERE interface_id = $1 ORDER BY wirelesslan_id",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;

        let stored_wireless_link_id = existing.wireless_link_id;
        let wireless_link_id = changes
            .wireless_link_id
            .unwrap_or(existing.wireless_link_id);
        let wireless_lans = changes
            .wireless_lans
            .as_deref()
            .unwrap_or(&existing.wireless_lans);
        let effective_vlan_translation_policy = changes
            .networking
            .vlan_translation_policy_id
            .flatten()
            .or(existing.networking.vlan_translation_policy_id);

        // Only a reference the payload actually attaches is newly attached; an
        // unchanged reference keeps its row and needs no new read right. The
        // update payload has no host field, so it can never move the interface.
        if wireless_link_id != stored_wireless_link_id
            && let Some(link_id) = wireless_link_id
        {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LINK_CONTENT_TYPE,
                "wireless_link_id",
                link_id,
            )
            .await?;
        }
        if effective_vlan_translation_policy != existing.networking.vlan_translation_policy_id
            && let Some(policy_id) = effective_vlan_translation_policy
        {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "networking.vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }
        let stored_lans: std::collections::HashSet<Uuid> =
            existing.wireless_lans.iter().copied().collect();
        let added_lans: Vec<Uuid> = changes
            .wireless_lans
            .as_deref()
            .map(|requested| {
                requested
                    .iter()
                    .copied()
                    .filter(|lan_id| !stored_lans.contains(lan_id))
                    .collect()
            })
            .unwrap_or_default();
        for lan_id in &added_lans {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LAN_CONTENT_TYPE,
                "wireless_lans",
                *lan_id,
            )
            .await?;
        }

        let name = changes.name.clone().unwrap_or(existing.name);
        let type_ = changes.type_.clone().unwrap_or(existing.type_);
        let label = changes.label.clone().unwrap_or(existing.label);
        let description = changes.description.clone().unwrap_or(existing.description);
        let enabled = changes.enabled.unwrap_or(existing.enabled);
        let mgmt_only = changes.mgmt_only.unwrap_or(existing.mgmt_only);
        let networking = changes.networking.apply(&existing.networking);
        networking.validate()?;

        sqlx::query(
            r#"
            UPDATE dcim_interface
            SET name = $2, _name = $2, type = $3, label = $4,
                description = $5, enabled = $6, mgmt_only = $7,
                (mtu, mode, speed, duplex, poe_mode, poe_type, rf_role, rf_channel,
                 rf_channel_frequency, rf_channel_width, tx_power, wwn, channel_id,
                 channels, cable_connector, cable_end, cable_positions, vlan_translation_policy_id) =
                (SELECT n.mtu, n.mode, n.speed, n.duplex, n.poe_mode, n.poe_type, n.rf_role, n.rf_channel,
                 n.rf_channel_frequency, n.rf_channel_width, n.tx_power, n.wwn, n.channel_id,
                 n.channels, n.cable_connector, n.cable_end, n.cable_positions, n.vlan_translation_policy_id
                 FROM jsonb_populate_record(NULL::dcim_interface, $8) n)
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(&name)
        .bind(&type_)
        .bind(&label)
        .bind(&description)
        .bind(enabled)
        .bind(mgmt_only)
        .bind(sqlx::types::Json(&networking))
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::Database(format!("Failed to update interface: {}", e)))?;

        Self::write_wireless_associations(
            &mut tx,
            id,
            &type_,
            wireless_link_id,
            wireless_lans,
            changes.wireless_lans.is_some(),
        )
        .await?;

        // Replay immediately before commit; the write may have waited on a row
        // lock, a trigger or the unique index.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Update,
                id,
                interface_policy_attributes(),
            )
            .await?;
        if wireless_link_id != stored_wireless_link_id
            && let Some(link_id) = wireless_link_id
        {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LINK_CONTENT_TYPE,
                "wireless_link_id",
                link_id,
            )
            .await?;
        }
        if effective_vlan_translation_policy != existing.networking.vlan_translation_policy_id
            && let Some(policy_id) = effective_vlan_translation_policy
        {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_VLAN_TRANSLATION_POLICY_CONTENT_TYPE,
                "networking.vlan_translation_policy_id",
                policy_id,
            )
            .await?;
        }
        for lan_id in &added_lans {
            authorize_interface_reference(
                &mut tx,
                authorize,
                INTERFACE_WIRELESS_LAN_CONTENT_TYPE,
                "wireless_lans",
                *lan_id,
            )
            .await?;
        }

        let record = Self::stored_row(&mut tx, id, authorize).await?;
        tx.commit().await.map_err(classify_sqlx_error_owned)?;
        Ok(record)
    }

    async fn bulk_create(
        &self,
        items: &[NewInterface],
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<BulkInterfaceResult, AppError> {
        for item in items {
            item.networking.validate()?;
        }
        let mut created = Vec::new();
        let mut errors = Vec::new();

        for item in items {
            // One transaction per item includes its authority decision and its M2M
            // rows. A refused or failed item leaves no partial interface behind and
            // the other items still commit.
            match self.create(item, authorize).await {
                Ok(record) => created.push(record),
                Err(e) => errors.push(format!("Failed to insert interface '{}': {}", item.name, e)),
            }
        }

        Ok(BulkInterfaceResult { created, errors })
    }

    async fn delete(
        &self,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut tx = self.begin_mutation().await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Delete,
                id,
                interface_policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established idempotent 204 contract.
        if let Some(_preimage) = Self::lock_preimage(&mut tx, id).await? {
            super::super::delete_guard::delete_inventory_record_in_transaction(
                &mut tx,
                "dcim_interface",
                id,
            )
            .await?;
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                tx.as_mut(),
                Action::Delete,
                id,
                interface_policy_attributes(),
            )
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
