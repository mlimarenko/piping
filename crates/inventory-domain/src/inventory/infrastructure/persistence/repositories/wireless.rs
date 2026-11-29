//! Native Wireless persistence over the existing baseline tables.
//!
//! All three kinds (`wireless.wirelesslangroup`, `wireless.wirelesslan`,
//! `wireless.wirelesslink`) are registered coarse public types: the row
//! predicate carries the identity and the `object_type` discriminator only, so no
//! typed facet is invented here. Reads take the caller's compiled predicate; every
//! writer takes the canonical transaction (READ COMMITTED, native tag
//! memberships, and — for a Wireless Link — the hardware graph) and decides its
//! object/reference authority on that same connection.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, Transaction, postgres::PgRow};
use uuid::Uuid;

use super::visibility_sql::{VisibilityColumns, push_visibility_expr};
use crate::access_control::domain::{Action, VisibilityPredicate};
use crate::errors::AppError;
use crate::inventory::application::InventoryMutationAuthorizer;
use crate::inventory::application::mutation_authorization::closed_reference_projection;
use crate::inventory::domain::content_type;
use crate::inventory::domain::wireless::{
    WirelessLan, WirelessLanGroup, WirelessLanGroupWrite, WirelessLanWrite, WirelessLink,
    WirelessLinkWrite, is_wireless_interface,
};
use crate::secrets::application::{ApplySecretFieldIntentInput, SecretFieldIntentService};
use crate::secrets::infrastructure::SqlxSecretRepository;
use crate::secrets::infrastructure::persistence::repositories::secret_repository::lock_field_intent_batch;
use crate::shared::list_query::{
    FilterKind, ListColumn, SortSpec, WhereState, filter_column, push_order_by, push_search_ilike,
    push_string_in, push_uuid_in,
};
use crate::shared::pagination::{clamp_limit, clamp_offset};
use crate::shared::row::col;

pub const WIRELESS_GROUP_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "parent_id",
        "t.parent_id",
        "parent_id",
        "t.parent_id",
        "wireless_lan_groups",
        "inventory.resources.fields.parent_id",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "t.owner_id",
        "owner_id",
        "t.owner_id",
        "owners",
        "inventory.resources.fields.owner_id",
    ),
    ListColumn::sortable("name", "t.name", "inventory.resources.fields.name"),
    ListColumn::sortable("slug", "t.slug", "inventory.resources.fields.slug"),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.resources.fields.description",
    ),
];
pub const WIRELESS_LAN_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "group_id",
        "t.group_id",
        "group_id",
        "t.group_id",
        "wireless_lan_groups",
        "inventory.resources.fields.group_id",
    ),
    ListColumn::fk_filter(
        "vlan_id",
        "t.vlan_id",
        "vlan_id",
        "t.vlan_id",
        "vlans",
        "inventory.resources.fields.vlan_id",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "t.tenant_id",
        "tenant_id",
        "t.tenant_id",
        "tenants",
        "inventory.resources.fields.tenant_id",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "t.owner_id",
        "owner_id",
        "t.owner_id",
        "owners",
        "inventory.resources.fields.owner_id",
    ),
    ListColumn::enum_filter(
        "scope_type",
        "(SELECT app_label || '.' || model FROM inventory_content_type WHERE id = t.scope_type_id)",
        "(SELECT app_label || '.' || model FROM inventory_content_type WHERE id = t.scope_type_id)",
        "inventory.resources.fields.scope_type",
    ),
    ListColumn::fk_filter(
        "scope_id",
        "t.scope_id",
        "scope_id",
        "t.scope_id",
        "scopes",
        "inventory.resources.fields.scope_id",
    ),
    ListColumn::enum_filter(
        "auth_type",
        "t.auth_type",
        "t.auth_type",
        "inventory.resources.fields.auth_type",
    ),
    ListColumn::enum_filter(
        "auth_cipher",
        "t.auth_cipher",
        "t.auth_cipher",
        "inventory.resources.fields.auth_cipher",
    ),
    ListColumn::sortable("ssid", "t.ssid", "inventory.resources.fields.ssid"),
    ListColumn::enum_filter(
        "status",
        "t.status",
        "t.status",
        "inventory.resources.fields.status",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.resources.fields.description",
    ),
];
pub const WIRELESS_LINK_COLUMNS: &[ListColumn] = &[
    ListColumn::fk_filter(
        "interface_a_id",
        "t.interface_a_id",
        "interface_a_id",
        "t.interface_a_id",
        "interfaces",
        "inventory.resources.fields.interface_a_id",
    ),
    ListColumn::fk_filter(
        "interface_b_id",
        "t.interface_b_id",
        "interface_b_id",
        "t.interface_b_id",
        "interfaces",
        "inventory.resources.fields.interface_b_id",
    ),
    ListColumn::fk_filter(
        "tenant_id",
        "t.tenant_id",
        "tenant_id",
        "t.tenant_id",
        "tenants",
        "inventory.resources.fields.tenant_id",
    ),
    ListColumn::fk_filter(
        "owner_id",
        "t.owner_id",
        "owner_id",
        "t.owner_id",
        "owners",
        "inventory.resources.fields.owner_id",
    ),
    ListColumn::enum_filter(
        "auth_type",
        "t.auth_type",
        "t.auth_type",
        "inventory.resources.fields.auth_type",
    ),
    ListColumn::enum_filter(
        "auth_cipher",
        "t.auth_cipher",
        "t.auth_cipher",
        "inventory.resources.fields.auth_cipher",
    ),
    ListColumn::sortable(
        "distance",
        "t.distance",
        "inventory.resources.fields.distance",
    ),
    ListColumn::enum_filter(
        "distance_unit",
        "t.distance_unit",
        "t.distance_unit",
        "inventory.resources.fields.distance_unit",
    ),
    ListColumn::sortable("ssid", "t.ssid", "inventory.resources.fields.ssid"),
    ListColumn::enum_filter(
        "status",
        "t.status",
        "t.status",
        "inventory.resources.fields.status",
    ),
    ListColumn::sortable(
        "description",
        "t.description",
        "inventory.resources.fields.description",
    ),
];

#[derive(Debug, Clone, Copy)]
pub enum WirelessKind {
    Group,
    Lan,
    Link,
}

/// The row predicate of `wireless.wirelesslangroup`. The class is a registered
/// coarse public type with empty declared keys, so a stored constraint naming
/// another facet is unrepresentable here and compiles to "no row", never to an
/// invented column.
const WIRELESS_GROUP_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'wireless.wirelesslangroup'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

const WIRELESS_LAN_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'wireless.wirelesslan'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

const WIRELESS_LINK_VISIBILITY_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'wireless.wirelesslink'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: None,
};

/// The declared reference types of a Wireless write. `users.owner` is an
/// admin-owned label model and every scope target is resolved from the stored
/// `scope_type` token; neither is guessed from a UUID.
const WIRELESS_GROUP_CONTENT_TYPE: &str = "wireless.wirelesslangroup";
const WIRELESS_LAN_CONTENT_TYPE: &str = "wireless.wirelesslan";
const WIRELESS_LINK_CONTENT_TYPE: &str = "wireless.wirelesslink";
const VLAN_CONTENT_TYPE: &str = "ipam.vlan";
const TENANT_CONTENT_TYPE: &str = "tenancy.tenant";
const INTERFACE_CONTENT_TYPE: &str = "dcim.interface";
const OWNER_CONTENT_TYPE: &str = "users.owner";

#[derive(Debug, Clone, Default)]
pub struct WirelessListFilter {
    pub search: Option<String>,
    pub sort: Option<SortSpec>,
    pub ids: Vec<(&'static str, Vec<Uuid>)>,
    pub strings: Vec<(&'static str, Vec<String>)>,
    /// The caller's typed Inventory row predicate. Applied by the page query, the
    /// total and the empty-page count fallback, so a total never counts a hidden
    /// row.
    pub visibility: Option<VisibilityPredicate>,
}

impl WirelessListFilter {
    fn push(
        &self,
        builder: &mut QueryBuilder<Postgres>,
        state: &mut WhereState,
        kind: WirelessKind,
    ) -> Result<(), AppError> {
        if let Some(predicate) = &self.visibility {
            state.and(builder);
            let columns = kind.visibility_columns();
            push_visibility_expr(builder, predicate, &columns);
        }
        for (param, values) in &self.ids {
            let column = filter_column(kind.columns(), "Wireless", param)?;
            if column.kind != FilterKind::Uuid {
                return Err(AppError::Validation(format!(
                    "Invalid UUID filter: {param}"
                )));
            }
            push_uuid_in(builder, state, column.sql, values);
        }
        for (param, values) in &self.strings {
            let column = filter_column(kind.columns(), "Wireless", param)?;
            push_string_in(builder, state, column.sql, values);
        }
        Ok(())
    }
}

impl WirelessKind {
    pub fn table(self) -> &'static str {
        match self {
            Self::Group => "wireless_wirelesslangroup",
            Self::Lan => "wireless_wirelesslan",
            Self::Link => "wireless_wirelesslink",
        }
    }
    pub fn columns(self) -> &'static [ListColumn] {
        match self {
            Self::Group => WIRELESS_GROUP_COLUMNS,
            Self::Lan => WIRELESS_LAN_COLUMNS,
            Self::Link => WIRELESS_LINK_COLUMNS,
        }
    }
    /// The canonical content type of a row of this kind.
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Group => WIRELESS_GROUP_CONTENT_TYPE,
            Self::Lan => WIRELESS_LAN_CONTENT_TYPE,
            Self::Link => WIRELESS_LINK_CONTENT_TYPE,
        }
    }
    /// The row-projection attributes of one object decision: the discriminator
    /// only, because the class declares no typed keys.
    pub fn policy_attributes(self) -> Value {
        json!({"object_type": self.content_type()})
    }
    pub fn visibility_columns(self) -> VisibilityColumns {
        match self {
            Self::Group => WIRELESS_GROUP_VISIBILITY_COLUMNS,
            Self::Lan => WIRELESS_LAN_VISIBILITY_COLUMNS,
            Self::Link => WIRELESS_LINK_VISIBILITY_COLUMNS,
        }
    }
    fn projection(self) -> String {
        let specific = match self {
            Self::Group => "t.name, t.slug, t.parent_id",
            Self::Lan => {
                "t.ssid, t.group_id, t.status, t.vlan_id, t.tenant_id, (SELECT app_label || '.' || model FROM inventory_content_type WHERE id = t.scope_type_id) AS scope_type, t.scope_id, t.auth_type, t.auth_cipher, t.auth_psk"
            }
            Self::Link => {
                "t.interface_a_id, t.interface_b_id, t.ssid, t.status, t.tenant_id, t.auth_type, t.auth_cipher, t.auth_psk, t.distance::float8 AS distance, t.distance_unit"
            }
        };
        format!(
            "t.id, {specific}, t.description, t.comments, t.owner_id, t.tags, t.custom_field_data, t.created, t.last_updated, t.external_id, t.piping_synced_at"
        )
    }
    fn label(self) -> &'static str {
        if matches!(self, Self::Group) {
            "t.name"
        } else {
            "t.ssid"
        }
    }
}

macro_rules! parse_wireless {
    ($fn_name:ident, $model:ident, $($field:ident),* $(,)?) => {
        fn $fn_name(row: &PgRow) -> Result<$model, AppError> {
            Ok($model {
                id: col(row, "id")?,
                $($field: col(row, stringify!($field))?,)*
                description: col(row, "description")?, comments: col(row, "comments")?,
                owner_id: col(row, "owner_id")?, tags: col(row, "tags")?,
                custom_fields: col(row, "custom_field_data")?, created: col(row, "created")?,
                last_updated: col(row, "last_updated")?, external_id: col(row, "external_id")?,
                piping_synced_at: col(row, "piping_synced_at")?,
            })
        }
    };
}
parse_wireless!(parse_group, WirelessLanGroup, name, slug, parent_id);
parse_wireless!(
    parse_lan,
    WirelessLan,
    ssid,
    group_id,
    status,
    vlan_id,
    tenant_id,
    scope_type,
    scope_id,
    auth_type,
    auth_cipher,
    auth_psk
);
parse_wireless!(
    parse_link,
    WirelessLink,
    interface_a_id,
    interface_b_id,
    ssid,
    status,
    tenant_id,
    auth_type,
    auth_cipher,
    auth_psk,
    distance,
    distance_unit
);

#[derive(Clone)]
pub struct SqlxWirelessRepository {
    pool: PgPool,
    secret_intents: Arc<SecretFieldIntentService<SqlxSecretRepository>>,
}

impl SqlxWirelessRepository {
    pub fn new(pool: PgPool) -> Self {
        let secret_intents = Arc::new(SecretFieldIntentService::new(Arc::new(
            SqlxSecretRepository::new(pool.clone()),
        )));
        Self {
            pool,
            secret_intents,
        }
    }

    async fn load<T>(
        connection: &mut PgConnection,
        kind: WirelessKind,
        id: Uuid,
        lock: bool,
        visibility: Option<&VisibilityPredicate>,
        parse: fn(&PgRow) -> Result<T, AppError>,
    ) -> Result<Option<T>, AppError> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT ");
        query
            .push(kind.projection())
            .push(" FROM ")
            .push(kind.table())
            .push(" t WHERE t.id = ")
            .push_bind(id);
        if let Some(predicate) = visibility {
            let columns = kind.visibility_columns();
            query.push(" AND ");
            push_visibility_expr(&mut query, predicate, &columns);
        }
        if lock {
            query.push(" FOR UPDATE OF t");
        }
        let row = query.build().fetch_optional(connection).await?;
        row.as_ref().map(parse).transpose()
    }

    async fn list<T>(
        &self,
        kind: WirelessKind,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: WirelessListFilter,
        parse: fn(&PgRow) -> Result<T, AppError>,
    ) -> Result<(Vec<T>, i64), AppError> {
        let from = format!(" FROM {} t", kind.table());
        let mut count = QueryBuilder::<Postgres>::new(format!("SELECT count(*){from}"));
        let mut condition = WhereState::new();
        push_search_ilike(
            &mut count,
            &mut condition,
            &[kind.label()],
            filter.search.as_deref(),
        );
        filter.push(&mut count, &mut condition, kind)?;
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;
        let mut query =
            QueryBuilder::<Postgres>::new(format!("SELECT {}{from}", kind.projection()));
        let mut condition = WhereState::new();
        push_search_ilike(
            &mut query,
            &mut condition,
            &[kind.label()],
            filter.search.as_deref(),
        );
        filter.push(&mut query, &mut condition, kind)?;
        push_order_by(&mut query, kind.columns(), filter.sort.as_ref(), "t.id");
        if filter.sort.is_some() {
            query.push(", t.id");
        }
        query
            .push(" LIMIT ")
            .push_bind(i64::from(clamp_limit(limit)))
            .push(" OFFSET ")
            .push_bind(i64::from(clamp_offset(offset)));
        let rows = query.build().fetch_all(&self.pool).await?;
        Ok((rows.iter().map(parse).collect::<Result<_, _>>()?, total))
    }

    pub async fn get_group(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<WirelessLanGroup>, AppError> {
        Self::load(
            &mut *self.pool.acquire().await?,
            WirelessKind::Group,
            id,
            false,
            (!visibility.is_always()).then_some(visibility),
            parse_group,
        )
        .await
    }
    pub async fn get_lan(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<WirelessLan>, AppError> {
        Self::load(
            &mut *self.pool.acquire().await?,
            WirelessKind::Lan,
            id,
            false,
            (!visibility.is_always()).then_some(visibility),
            parse_lan,
        )
        .await
    }
    pub async fn get_link(
        &self,
        id: Uuid,
        visibility: &VisibilityPredicate,
    ) -> Result<Option<WirelessLink>, AppError> {
        Self::load(
            &mut *self.pool.acquire().await?,
            WirelessKind::Link,
            id,
            false,
            (!visibility.is_always()).then_some(visibility),
            parse_link,
        )
        .await
    }
    pub async fn list_groups(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: WirelessListFilter,
    ) -> Result<(Vec<WirelessLanGroup>, i64), AppError> {
        self.list(WirelessKind::Group, limit, offset, filter, parse_group)
            .await
    }
    pub async fn list_lans(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: WirelessListFilter,
    ) -> Result<(Vec<WirelessLan>, i64), AppError> {
        self.list(WirelessKind::Lan, limit, offset, filter, parse_lan)
            .await
    }
    pub async fn list_links(
        &self,
        limit: Option<u32>,
        offset: Option<u32>,
        filter: WirelessListFilter,
    ) -> Result<(Vec<WirelessLink>, i64), AppError> {
        self.list(WirelessKind::Link, limit, offset, filter, parse_link)
            .await
    }

    /// The canonical native write transaction: READ COMMITTED so the decision
    /// taken after a lock wait sees the authority committed during it, then the
    /// native tag memberships, then — only for a Wireless Link, which also writes
    /// the `dcim_interface.wireless_link` reverse association — the hardware
    /// graph.
    async fn begin_mutation(
        &self,
        kind: WirelessKind,
    ) -> Result<Transaction<'static, Postgres>, AppError> {
        let mut transaction = super::write_transaction::begin(&self.pool).await?;
        if matches!(kind, WirelessKind::Link) {
            super::dcim::hardware_graph::lock_hardware_graph(&mut transaction).await?;
        }
        Ok(transaction)
    }

    pub async fn delete(
        &self,
        kind: WirelessKind,
        id: Uuid,
        authorize: &mut dyn InventoryMutationAuthorizer,
    ) -> Result<(), AppError> {
        let mut transaction = self.begin_mutation(kind).await?;
        // Delete authority is decided on the requested identity inside the write
        // transaction, before the shared guard scans the graph.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                kind.policy_attributes(),
            )
            .await?;
        // Lock the persisted row the guard is about to remove; a missing row keeps
        // the established 404 contract.
        let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
        query
            .push(kind.table())
            .push(" WHERE id = ")
            .push_bind(id)
            .push(" FOR UPDATE");
        let locked: Option<Uuid> = query
            .build_query_scalar()
            .fetch_optional(&mut *transaction)
            .await?;
        if locked.is_none() {
            return Err(AppError::NotFound("Wireless object not found".into()));
        }
        let deleted = super::delete_guard::delete_inventory_record_in_transaction(
            &mut transaction,
            kind.table(),
            id,
        )
        .await?;
        if deleted == 0 {
            return Err(AppError::NotFound("Wireless object not found".into()));
        }
        // The guard scans referencing rows after the first decision; replay the
        // same identity before commit.
        authorize
            .authorize(
                transaction.as_mut(),
                Action::Delete,
                id,
                kind.policy_attributes(),
            )
            .await?;
        transaction.commit().await?;
        Ok(())
    }

    async fn save_group(
        connection: &mut PgConnection,
        value: &WirelessLanGroup,
        update: bool,
    ) -> Result<(), AppError> {
        value.validate()?;
        // Serialize hierarchy changes so concurrent reparenting cannot create a cycle.
        sqlx::query("SELECT pg_advisory_xact_lock(917701)")
            .execute(&mut *connection)
            .await?;
        let mut parent = value.parent_id;
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = parent {
            if id == value.id || !seen.insert(id) || seen.len() > 200 {
                return Err(AppError::Validation(
                    "Wireless LAN group hierarchy contains a cycle or exceeds 200 levels".into(),
                ));
            }
            let row = sqlx::query("SELECT parent_id FROM wireless_wirelesslangroup WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *connection)
                .await?
                .ok_or_else(|| AppError::Validation("parent_id does not exist".into()))?;
            parent = col(&row, "parent_id")?;
        }
        let sql = if update {
            "UPDATE wireless_wirelesslangroup SET name = $2, slug = $3, parent_id = $4, description = $5, comments = $6, owner_id = $7, tags = $8, custom_field_data = $9, external_id = $10, piping_synced_at = $11, last_updated = now() WHERE id = $1"
        } else {
            "INSERT INTO wireless_wirelesslangroup (id, name, slug, parent_id, description, comments, owner_id, tags, custom_field_data, external_id, piping_synced_at, created, last_updated, lft, rght, tree_id, level) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now(), now(), 0, 0, 0, 0)"
        };
        sqlx::query(sql)
            .bind(value.id)
            .bind(&value.name)
            .bind(&value.slug)
            .bind(value.parent_id)
            .bind(&value.description)
            .bind(&value.comments)
            .bind(value.owner_id)
            .bind(&value.tags)
            .bind(&value.custom_fields)
            .bind(value.external_id)
            .bind(value.piping_synced_at)
            .execute(connection)
            .await?;
        Ok(())
    }

    async fn save_lan(
        connection: &mut PgConnection,
        value: &WirelessLan,
        update: bool,
    ) -> Result<(), AppError> {
        value.validate()?;
        let scope_type_id =
            if let (Some(token), Some(id)) = (value.scope_type.as_deref(), value.scope_id) {
                let def = crate::inventory::domain::content_type::CONTENT_TYPES
                    .iter()
                    .find(|def| def.token() == token)
                    .ok_or_else(|| AppError::Validation("Unknown scope_type".into()))?;
                let mut query = QueryBuilder::<Postgres>::new("SELECT id FROM ");
                query
                    .push(def.table)
                    .push(" WHERE id = ")
                    .push_bind(id)
                    .push(" FOR KEY SHARE");
                if query
                    .build()
                    .fetch_optional(&mut *connection)
                    .await?
                    .is_none()
                {
                    return Err(AppError::Validation("scope_id does not exist".into()));
                }
                let row = sqlx::query(
                    "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
                )
                .bind(def.app_label)
                .bind(def.model)
                .fetch_one(&mut *connection)
                .await?;
                Some(col::<Uuid>(&row, "id")?)
            } else {
                None
            };
        let sql = if update {
            "UPDATE wireless_wirelesslan SET ssid = $2, group_id = $3, status = $4, vlan_id = $5, tenant_id = $6, scope_type_id = $7, scope_id = $8, auth_type = $9, auth_cipher = $10, auth_psk = $11, description = $12, comments = $13, owner_id = $14, tags = $15, custom_field_data = $16, external_id = $17, piping_synced_at = $18, last_updated = now() WHERE id = $1"
        } else {
            "INSERT INTO wireless_wirelesslan (id, ssid, group_id, status, vlan_id, tenant_id, scope_type_id, scope_id, auth_type, auth_cipher, auth_psk, description, comments, owner_id, tags, custom_field_data, external_id, piping_synced_at, created, last_updated) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, now(), now())"
        };
        sqlx::query(sql)
            .bind(value.id)
            .bind(&value.ssid)
            .bind(value.group_id)
            .bind(&value.status)
            .bind(value.vlan_id)
            .bind(value.tenant_id)
            .bind(scope_type_id)
            .bind(value.scope_id)
            .bind(&value.auth_type)
            .bind(&value.auth_cipher)
            .bind(&value.auth_psk)
            .bind(&value.description)
            .bind(&value.comments)
            .bind(value.owner_id)
            .bind(&value.tags)
            .bind(&value.custom_fields)
            .bind(value.external_id)
            .bind(value.piping_synced_at)
            .execute(connection)
            .await?;
        Ok(())
    }

    async fn save_link(
        connection: &mut PgConnection,
        value: &WirelessLink,
        update: bool,
    ) -> Result<(), AppError> {
        value.validate()?;
        let mut endpoints = [value.interface_a_id, value.interface_b_id];
        endpoints.sort();
        // Lock in UUID order, shared with Interface association/type updates.
        for id in endpoints {
            let row = sqlx::query("SELECT type FROM dcim_interface WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *connection)
                .await?
                .ok_or_else(|| {
                    AppError::Validation("Wireless link interface does not exist".into())
                })?;
            let kind: String = col(&row, "type")?;
            if !is_wireless_interface(&kind) {
                return Err(AppError::Validation(
                    "Wireless link endpoints must be wireless interfaces".into(),
                ));
            }
        }
        let sql = if update {
            "UPDATE wireless_wirelesslink SET interface_a_id = $2, interface_b_id = $3, ssid = $4, status = $5, tenant_id = $6, auth_type = $7, auth_cipher = $8, auth_psk = $9, distance = $10, distance_unit = $11, description = $12, comments = $13, owner_id = $14, tags = $15, custom_field_data = $16, external_id = $17, piping_synced_at = $18, last_updated = now() WHERE id = $1"
        } else {
            "INSERT INTO wireless_wirelesslink (id, interface_a_id, interface_b_id, ssid, status, tenant_id, auth_type, auth_cipher, auth_psk, distance, distance_unit, description, comments, owner_id, tags, custom_field_data, external_id, piping_synced_at, created, last_updated) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, now(), now())"
        };
        // Postgres accepts float8 assignment to NUMERIC(8,2); the domain range is checked above.
        sqlx::query(sql)
            .bind(value.id)
            .bind(value.interface_a_id)
            .bind(value.interface_b_id)
            .bind(&value.ssid)
            .bind(&value.status)
            .bind(value.tenant_id)
            .bind(&value.auth_type)
            .bind(&value.auth_cipher)
            .bind(&value.auth_psk)
            .bind(value.distance)
            .bind(&value.distance_unit)
            .bind(&value.description)
            .bind(&value.comments)
            .bind(value.owner_id)
            .bind(&value.tags)
            .bind(&value.custom_fields)
            .bind(value.external_id)
            .bind(value.piping_synced_at)
            .execute(&mut *connection)
            .await?;
        // Interface.wireless_link is the canonical reverse association, not an independent choice.
        sqlx::query("UPDATE dcim_interface SET wireless_link_id = NULL WHERE wireless_link_id = $1 AND NOT (id = ANY($2))").bind(value.id).bind(&endpoints[..]).execute(&mut *connection).await?;
        sqlx::query("UPDATE dcim_interface SET wireless_link_id = $1 WHERE id = ANY($2)")
            .bind(value.id)
            .bind(&endpoints[..])
            .execute(connection)
            .await?;
        Ok(())
    }
}

/// One persisted reference a Wireless write attaches. `token` is the stored
/// declared type — for the polymorphic scope it is the stored `scope_type`, never
/// a guess from the id.
struct WirelessReference {
    field: &'static str,
    token: String,
    id: Uuid,
}

/// The references of one Wireless record, derived from the record itself so a
/// create decides exactly what it attaches.
trait WirelessReferences {
    fn references(&self) -> Vec<WirelessReference>;

    /// The references whose stored value or declared type this write changes. An
    /// unchanged reference keeps its row and needs no new `Read`; a removed
    /// reference attaches nothing.
    fn changed_references(&self, previous: &Self) -> Vec<WirelessReference> {
        let stored = previous.references();
        self.references()
            .into_iter()
            .filter(|candidate| {
                !stored.iter().any(|value| {
                    value.field == candidate.field
                        && value.token == candidate.token
                        && value.id == candidate.id
                })
            })
            .collect()
    }
}

impl WirelessReferences for WirelessLanGroup {
    fn references(&self) -> Vec<WirelessReference> {
        [
            ("parent_id", WIRELESS_GROUP_CONTENT_TYPE, self.parent_id),
            ("owner_id", OWNER_CONTENT_TYPE, self.owner_id),
        ]
        .into_iter()
        .filter_map(|(field, token, id)| {
            id.map(|id| WirelessReference {
                field,
                token: token.to_string(),
                id,
            })
        })
        .collect()
    }
}

impl WirelessReferences for WirelessLan {
    fn references(&self) -> Vec<WirelessReference> {
        let mut references: Vec<WirelessReference> = [
            ("group_id", WIRELESS_GROUP_CONTENT_TYPE, self.group_id),
            ("vlan_id", VLAN_CONTENT_TYPE, self.vlan_id),
            ("tenant_id", TENANT_CONTENT_TYPE, self.tenant_id),
            ("owner_id", OWNER_CONTENT_TYPE, self.owner_id),
        ]
        .into_iter()
        .filter_map(|(field, token, id)| {
            id.map(|id| WirelessReference {
                field,
                token: token.to_string(),
                id,
            })
        })
        .collect();
        // The polymorphic scope is one reference: its target type is the stored
        // `scope_type`, so changing either half attaches a different row.
        if let (Some(token), Some(id)) = (self.scope_type.as_deref(), self.scope_id) {
            references.push(WirelessReference {
                field: "scope_id",
                token: token.to_string(),
                id,
            });
        }
        references
    }
}

impl WirelessReferences for WirelessLink {
    fn references(&self) -> Vec<WirelessReference> {
        // Endpoints come in ascending id order, the order `save_link` locks them,
        // so two concurrent writers cannot invert the interface row order.
        let mut endpoints = [
            ("interface_a_id", self.interface_a_id),
            ("interface_b_id", self.interface_b_id),
        ];
        endpoints.sort_unstable_by_key(|(_, id)| *id);
        let mut references: Vec<WirelessReference> = endpoints
            .into_iter()
            .map(|(field, id)| WirelessReference {
                field,
                token: INTERFACE_CONTENT_TYPE.to_string(),
                id,
            })
            .collect();
        if let Some(id) = self.tenant_id {
            references.push(WirelessReference {
                field: "tenant_id",
                token: TENANT_CONTENT_TYPE.to_string(),
                id,
            });
        }
        if let Some(id) = self.owner_id {
            references.push(WirelessReference {
                field: "owner_id",
                token: OWNER_CONTENT_TYPE.to_string(),
                id,
            });
        }
        references
    }
}

/// Authorize one persisted reference row for `Read` on its own identity, locked
/// `FOR SHARE` first so authority is decided on the row that will actually be
/// referenced. Only the registry's closed projection reaches the evaluator; the
/// table comes from the registry, never from the id.
async fn authorize_wireless_reference(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    reference: &WirelessReference,
) -> Result<(), AppError> {
    let definition = content_type::by_token(&reference.token).ok_or_else(|| {
        AppError::Validation(format!("Unknown reference type: {}", reference.token))
    })?;
    let mut query = QueryBuilder::<Postgres>::new("SELECT to_jsonb(t) FROM ");
    query
        .push(definition.table)
        .push(" t WHERE t.id = ")
        .push_bind(reference.id)
        .push(" FOR SHARE");
    let row: Option<Value> = query
        .build_query_scalar()
        .fetch_optional(&mut **transaction)
        .await?;
    let row =
        row.ok_or_else(|| AppError::Validation(format!("{} does not exist", reference.field)))?;
    authorize
        .authorize(
            transaction.as_mut(),
            Action::Read,
            reference.id,
            closed_reference_projection(&reference.token, &row)?,
        )
        .await
}

/// The `Read` decisions of every reference a create attaches.
async fn authorize_wireless_references<T: WirelessReferences>(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    record: &T,
) -> Result<(), AppError> {
    for reference in record.references() {
        authorize_wireless_reference(transaction, authorize, &reference).await?;
    }
    Ok(())
}

/// The `Read` decisions of the references an update actually changes.
async fn authorize_changed_wireless_references<T: WirelessReferences>(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    record: &T,
    previous: &T,
) -> Result<(), AppError> {
    for reference in record.changed_references(previous) {
        authorize_wireless_reference(transaction, authorize, &reference).await?;
    }
    Ok(())
}

/// The object decision of one Wireless write on the writer's own transaction.
async fn authorize_wireless_object(
    transaction: &mut Transaction<'_, Postgres>,
    authorize: &mut dyn InventoryMutationAuthorizer,
    kind: WirelessKind,
    action: Action,
    id: Uuid,
) -> Result<(), AppError> {
    authorize
        .authorize(transaction.as_mut(), action, id, kind.policy_attributes())
        .await
}

macro_rules! wireless_mutations {
    ($create:ident, $update:ident, $record:ident, $write:ident, $kind:ident, $parse:ident, $save:ident) => {
        impl SqlxWirelessRepository {
            pub async fn $create(
                &self,
                value: $record,
                inputs: Vec<ApplySecretFieldIntentInput>,
                authorize: &mut dyn InventoryMutationAuthorizer,
            ) -> Result<$record, AppError> {
                let inputs =
                    SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
                let mut tx = self.begin_mutation(WirelessKind::$kind).await?;
                // Keep hierarchy, secret-batch and entity locks in the same order as update.
                if matches!(WirelessKind::$kind, WirelessKind::Group) {
                    sqlx::query("SELECT pg_advisory_xact_lock(917701)")
                        .execute(&mut *tx)
                        .await?;
                }
                lock_field_intent_batch(&mut tx, &inputs).await?;
                // The object decision precedes the references and the insert, so an
                // unauthorized caller cannot probe a reference or a conflict.
                authorize_wireless_object(
                    &mut tx,
                    authorize,
                    WirelessKind::$kind,
                    Action::Create,
                    value.id,
                )
                .await?;
                authorize_wireless_references(&mut tx, authorize, &value).await?;
                Self::$save(&mut tx, &value, false).await?;
                self.secret_intents
                    .apply_intents_in_transaction(&mut tx, inputs)
                    .await?;
                // The insert and its FK waits can outlive the first decisions;
                // replay them before the row is released to the commit.
                authorize_wireless_object(
                    &mut tx,
                    authorize,
                    WirelessKind::$kind,
                    Action::Create,
                    value.id,
                )
                .await?;
                authorize_wireless_references(&mut tx, authorize, &value).await?;
                let result =
                    Self::load(&mut tx, WirelessKind::$kind, value.id, false, None, $parse)
                        .await?
                        .ok_or_else(|| {
                            AppError::NotFound("Wireless object not found after insert".into())
                        })?;
                tx.commit().await?;
                Ok(result)
            }
            pub async fn $update(
                &self,
                id: Uuid,
                changes: $write,
                inputs: Vec<ApplySecretFieldIntentInput>,
                authorize: &mut dyn InventoryMutationAuthorizer,
            ) -> Result<Option<$record>, AppError> {
                let inputs =
                    SecretFieldIntentService::<SqlxSecretRepository>::validate_inputs(inputs)?;
                let mut tx = self.begin_mutation(WirelessKind::$kind).await?;
                // Hierarchy lock must precede the row lock on both create and update paths.
                if matches!(WirelessKind::$kind, WirelessKind::Group) {
                    sqlx::query("SELECT pg_advisory_xact_lock(917701)")
                        .execute(&mut *tx)
                        .await?;
                }
                lock_field_intent_batch(&mut tx, &inputs).await?;
                let Some(mut value) =
                    Self::load(&mut tx, WirelessKind::$kind, id, true, None, $parse).await?
                else {
                    return Ok(None);
                };
                let previous = value.clone();
                changes.apply(&mut value)?;
                // Update is its own decision on the locked preimage: no standalone
                // record Read is claimed, and an unchanged reference stays as it is.
                authorize_wireless_object(
                    &mut tx,
                    authorize,
                    WirelessKind::$kind,
                    Action::Update,
                    id,
                )
                .await?;
                authorize_changed_wireless_references(&mut tx, authorize, &value, &previous)
                    .await?;
                Self::$save(&mut tx, &value, true).await?;
                self.secret_intents
                    .apply_intents_in_transaction(&mut tx, inputs)
                    .await?;
                // Replay immediately before commit; the write may have waited on a
                // row lock.
                authorize_wireless_object(
                    &mut tx,
                    authorize,
                    WirelessKind::$kind,
                    Action::Update,
                    id,
                )
                .await?;
                authorize_changed_wireless_references(&mut tx, authorize, &value, &previous)
                    .await?;
                let result =
                    Self::load(&mut tx, WirelessKind::$kind, id, false, None, $parse).await?;
                tx.commit().await?;
                Ok(result)
            }
        }
    };
}
wireless_mutations!(
    create_group,
    update_group,
    WirelessLanGroup,
    WirelessLanGroupWrite,
    Group,
    parse_group,
    save_group
);
wireless_mutations!(
    create_lan,
    update_lan,
    WirelessLan,
    WirelessLanWrite,
    Lan,
    parse_lan,
    save_lan
);
wireless_mutations!(
    create_link,
    update_link,
    WirelessLink,
    WirelessLinkWrite,
    Link,
    parse_link,
    save_link
);
