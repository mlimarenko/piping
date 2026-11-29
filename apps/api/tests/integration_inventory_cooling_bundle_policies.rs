//! PIP-368: cooling facilities/ports/templates and cable bundles
//! (`dcim.coolingsource`, `dcim.coolingfeed`, `dcim.coolingintake`,
//! `dcim.coolingoutflow`, `dcim.coolingintaketemplate`,
//! `dcim.coolingoutflowtemplate`, `dcim.cablebundle`) are read through the
//! caller's typed Inventory row predicate and written through the
//! transaction-bound mutation port.
//!
//! Every one of those classes is a registered coarse public type: the closed
//! projection is the `object_type` discriminator plus the row identity, so no
//! typed facet, label or connection-target ceiling exists here. A create
//! read-authorizes each reference it attaches (site/location, cooling
//! source/rack/tenant, device/module/cooling counterpart, device/module type);
//! an update reads only the references it changes. Update and Delete are their
//! own decisions on the locked preimage.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The six cooling families share one contract. `path` and `table` are trusted
/// compile-time constants selected from this list, never caller input.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Source,
    Feed,
    Intake,
    Outflow,
    IntakeTemplate,
    OutflowTemplate,
}

impl Kind {
    const ALL: [Kind; 6] = [
        Kind::Source,
        Kind::Feed,
        Kind::Intake,
        Kind::Outflow,
        Kind::IntakeTemplate,
        Kind::OutflowTemplate,
    ];

    fn path(self) -> &'static str {
        match self {
            Self::Source => "/api/v1/inventory/cooling-sources",
            Self::Feed => "/api/v1/inventory/cooling-feeds",
            Self::Intake => "/api/v1/inventory/cooling-intakes",
            Self::Outflow => "/api/v1/inventory/cooling-outflows",
            Self::IntakeTemplate => "/api/v1/inventory/cooling-intake-templates",
            Self::OutflowTemplate => "/api/v1/inventory/cooling-outflow-templates",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::Source => "dcim_coolingsource",
            Self::Feed => "dcim_coolingfeed",
            Self::Intake => "dcim_coolingintake",
            Self::Outflow => "dcim_coolingoutflow",
            Self::IntakeTemplate => "dcim_coolingintaketemplate",
            Self::OutflowTemplate => "dcim_coolingoutflowtemplate",
        }
    }

    /// The exact stored payload columns of one kind: the structural ids and every
    /// stored column. Template kinds declare no tags and no custom fields.
    fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Source => &[
                "id",
                "coolingfeed_count",
                "custom_fields",
                "name",
                "type",
                "status",
                "fluid_type",
                "cooling_capacity",
                "site_id",
                "location_id",
                "description",
                "comments",
                "owner_id",
                "tags",
                "created",
                "last_updated",
                "external_id",
                "piping_synced_at",
            ],
            Self::Feed => &[
                "id",
                "custom_fields",
                "name",
                "status",
                "cooling_capacity",
                "max_flow",
                "max_flow_unit",
                "cooling_source_id",
                "rack_id",
                "tenant_id",
                "description",
                "comments",
                "owner_id",
                "tags",
                "created",
                "last_updated",
                "external_id",
                "piping_synced_at",
            ],
            Self::Intake => &[
                "id",
                "custom_fields",
                "name",
                "label",
                "type",
                "diameter",
                "diameter_unit",
                "max_flow",
                "max_flow_unit",
                "device_id",
                "module_id",
                "cooling_outflow_id",
                "description",
                "owner_id",
                "tags",
                "created",
                "last_updated",
                "external_id",
                "piping_synced_at",
            ],
            Self::Outflow => &[
                "id",
                "custom_fields",
                "name",
                "label",
                "type",
                "diameter",
                "diameter_unit",
                "device_id",
                "module_id",
                "cooling_intake_id",
                "description",
                "owner_id",
                "tags",
                "created",
                "last_updated",
                "external_id",
                "piping_synced_at",
            ],
            Self::IntakeTemplate => &[
                "id",
                "name",
                "label",
                "type",
                "diameter",
                "diameter_unit",
                "max_flow",
                "max_flow_unit",
                "device_type_id",
                "module_type_id",
                "description",
                "created",
                "last_updated",
                "external_id",
                "piping_synced_at",
            ],
            Self::OutflowTemplate => &[
                "id",
                "name",
                "label",
                "type",
                "diameter",
                "diameter_unit",
                "device_type_id",
                "module_type_id",
                "cooling_intake_id",
                "description",
                "created",
                "last_updated",
                "external_id",
                "piping_synced_at",
            ],
        }
    }
}

const CABLE_BUNDLE_PATH: &str = "/api/v1/inventory/cable-bundles";
const CABLE_BUNDLE_TABLE: &str = "dcim_cablebundle";

const CABLE_BUNDLE_KEYS: &[&str] = &[
    "id",
    "external_id",
    "name",
    "description",
    "comments",
    "owner_id",
    "tags",
    "custom_fields",
    "created",
    "last_updated",
    "piping_synced_at",
];

async fn seed_restricted_user(pool: &PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-user-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    Ok((user, username))
}

async fn login(app: &Router, username: &str) -> TestResult<String> {
    common::login_and_get_cookie(app, username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| format!("login failed for {username}").into())
}

async fn publish_policy(app: &Router, admin: &str, body: &Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, _response) = common::request_with_auth(
        app,
        "POST",
        POLICIES,
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}").into());
    }
    Ok(())
}

fn read_policy(user: Uuid, name: &str, resource_types: &[&str], resources: Vec<String>) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": resource_types,
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

/// One Inventory grant for the given mutation actions on the given objects, or on
/// every Inventory row when `ids` is empty.
fn action_policy(user: Uuid, name: &str, actions: &[&str], ids: &[Uuid]) -> Value {
    let resources = if ids.is_empty() {
        vec!["*".to_string()]
    } else {
        ids.iter().map(|id| format!("inventory:{id}")).collect()
    };
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

fn inventory_read(user: Uuid, name: &str, ids: &[Uuid]) -> Value {
    read_policy(
        user,
        name,
        &["inventory"],
        ids.iter().map(|id| format!("inventory:{id}")).collect(),
    )
}

async fn request(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), Some(cookie), None)
            .await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

fn response_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

fn expected_keys(keys: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
    keys.sort();
    keys
}

fn item_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

async fn count_named(pool: &PgPool, table: &str, name: &str) -> TestResult<i64> {
    let sql = match table {
        "dcim_coolingsource" => "SELECT count(*) FROM dcim_coolingsource WHERE name = $1",
        "dcim_coolingfeed" => "SELECT count(*) FROM dcim_coolingfeed WHERE name = $1",
        "dcim_coolingintake" => "SELECT count(*) FROM dcim_coolingintake WHERE name = $1",
        "dcim_coolingoutflow" => "SELECT count(*) FROM dcim_coolingoutflow WHERE name = $1",
        "dcim_coolingintaketemplate" => {
            "SELECT count(*) FROM dcim_coolingintaketemplate WHERE name = $1"
        }
        "dcim_coolingoutflowtemplate" => {
            "SELECT count(*) FROM dcim_coolingoutflowtemplate WHERE name = $1"
        }
        "dcim_cablebundle" => "SELECT count(*) FROM dcim_cablebundle WHERE name = $1",
        other => return Err(format!("untrusted table {other}").into()),
    };
    Ok(sqlx::query_scalar(sql).bind(name).fetch_one(pool).await?)
}

async fn seed_site(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id,custom_field_data,name,slug,status,facility,description,\
         physical_address,shipping_address,comments) \
         VALUES ($1,'{}'::jsonb,$2,$2,'active','','','','','')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_location(pool: &PgPool, site: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_location (id,custom_field_data,name,slug,description,lft,rght,tree_id,\
         level,site_id,status,facility,comments) \
         VALUES ($1,'{}'::jsonb,$2,$2,'',0,0,0,0,$3,'active','','')",
    )
    .bind(id)
    .bind(name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_rack(pool: &PgPool, site: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_rack (id,custom_field_data,name,status,serial,width,u_height,desc_units,\
         comments,site_id,description,starting_unit) \
         VALUES ($1,'{}'::jsonb,$2,'active','',19,42,false,'',$3,'',1)",
    )
    .bind(id)
    .bind(name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_tenant(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id,custom_field_data,name,slug,description,comments) \
         VALUES ($1,'{}'::jsonb,$2,$2,'','')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn device_type_of(pool: &PgPool, device: Uuid) -> TestResult<Uuid> {
    Ok(
        sqlx::query_scalar("SELECT device_type_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(pool)
            .await?,
    )
}

/// A real `dcim_module` with the manufacturer, module type and module bay rows its
/// foreign keys require; returns the module and its module type.
async fn seed_module(pool: &PgPool, device: Uuid, prefix: &str) -> TestResult<(Uuid, Uuid)> {
    let manufacturer = Uuid::now_v7();
    let module_type = Uuid::now_v7();
    let module_bay = Uuid::now_v7();
    let module = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(manufacturer)
    .bind(format!("{prefix}-mfr-{}", unique_suffix()))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_moduletype \
         (id, custom_field_data, model, part_number, comments, manufacturer_id, description, module_count) \
         VALUES ($1, '{}'::jsonb, $2, '', '', $3, '', 0)",
    )
    .bind(module_type)
    .bind(format!("{prefix}-mt-{}", unique_suffix()))
    .bind(manufacturer)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_modulebay \
         (id, custom_field_data, name, label, \"position\", description, device_id, module_id, level, lft, rght, tree_id) \
         VALUES ($1, '{}'::jsonb, $2, '', '1', '', $3, NULL, 0, 1, 2, 1)",
    )
    .bind(module_bay)
    .bind(format!("{prefix}-bay-{}", unique_suffix()))
    .bind(device)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO dcim_module \
         (id, custom_field_data, serial, comments, device_id, module_bay_id, module_type_id, description, status) \
         VALUES ($1, '{}'::jsonb, '', '', $2, $3, $4, '', 'active')",
    )
    .bind(module)
    .bind(device)
    .bind(module_bay)
    .bind(module_type)
    .execute(pool)
    .await?;
    Ok((module, module_type))
}

async fn seed_cooling_source(pool: &PgPool, site: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_coolingsource \
         (id,custom_field_data,name,type,status,site_id,description,comments) \
         VALUES ($1,'{}'::jsonb,$2,'chiller','active',$3,'','')",
    )
    .bind(id)
    .bind(name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_cooling_intake(pool: &PgPool, device: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_coolingintake \
         (id,custom_field_data,name,label,type,device_id,description) \
         VALUES ($1,'{}'::jsonb,$2,'','uqd',$3,'')",
    )
    .bind(id)
    .bind(name)
    .bind(device)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_cable_bundle(pool: &PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_cablebundle (id,custom_field_data,name,description,comments) \
         VALUES ($1,'{}'::jsonb,$2,'','')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A directly stored document the public payload can never write.
const STORED_DOCUMENT: &str = r#"{"pip368_secret_marker":"must-not-leak"}"#;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    A,
    B,
    Hidden,
}

impl Slot {
    fn label(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::Hidden => "hidden",
        }
    }
}

/// The shared reference rows of one read fixture. `A` and `B` rows are readable,
/// the `Hidden` row is not granted and must be invisible.
struct ReadFixture {
    site_a: Uuid,
    site_b: Uuid,
    device_a: Uuid,
    device_b: Uuid,
    device_type_a: Uuid,
    device_type_b: Uuid,
    source_a: Uuid,
    source_b: Uuid,
}

async fn seed_kind_row(
    pool: &PgPool,
    kind: Kind,
    fixture: &ReadFixture,
    namespace: &str,
    slot: Slot,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{namespace}-{}", slot.label());
    let site = if slot == Slot::B {
        fixture.site_b
    } else {
        fixture.site_a
    };
    let device = if slot == Slot::B {
        fixture.device_b
    } else {
        fixture.device_a
    };
    let device_type = if slot == Slot::B {
        fixture.device_type_b
    } else {
        fixture.device_type_a
    };
    let source = if slot == Slot::B {
        fixture.source_b
    } else {
        fixture.source_a
    };
    match kind {
        Kind::Source => {
            let type_ = if slot == Slot::B { "crac" } else { "chiller" };
            sqlx::query(
                "INSERT INTO dcim_coolingsource \
                 (id,custom_field_data,name,type,status,site_id,description,comments) \
                 VALUES ($1,$2::jsonb,$3,$4,'active',$5,'','')",
            )
            .bind(id)
            .bind(STORED_DOCUMENT)
            .bind(&name)
            .bind(type_)
            .bind(site)
            .execute(pool)
            .await?;
        }
        Kind::Feed => {
            sqlx::query(
                "INSERT INTO dcim_coolingfeed \
                 (id,custom_field_data,name,status,cooling_source_id,description,comments) \
                 VALUES ($1,$2::jsonb,$3,'active',$4,'','')",
            )
            .bind(id)
            .bind(STORED_DOCUMENT)
            .bind(&name)
            .bind(source)
            .execute(pool)
            .await?;
        }
        Kind::Intake => {
            let type_ = if slot == Slot::B { "qdc" } else { "uqd" };
            sqlx::query(
                "INSERT INTO dcim_coolingintake \
                 (id,custom_field_data,name,label,type,device_id,description) \
                 VALUES ($1,$2::jsonb,$3,'',$4,$5,'')",
            )
            .bind(id)
            .bind(STORED_DOCUMENT)
            .bind(&name)
            .bind(type_)
            .bind(device)
            .execute(pool)
            .await?;
        }
        Kind::Outflow => {
            let type_ = if slot == Slot::B { "qdc" } else { "uqd" };
            sqlx::query(
                "INSERT INTO dcim_coolingoutflow \
                 (id,custom_field_data,name,label,type,device_id,description) \
                 VALUES ($1,$2::jsonb,$3,'',$4,$5,'')",
            )
            .bind(id)
            .bind(STORED_DOCUMENT)
            .bind(&name)
            .bind(type_)
            .bind(device)
            .execute(pool)
            .await?;
        }
        Kind::IntakeTemplate => {
            sqlx::query(
                "INSERT INTO dcim_coolingintaketemplate \
                 (id,name,label,type,device_type_id,description) \
                 VALUES ($1,$2,'','uqd',$3,'')",
            )
            .bind(id)
            .bind(&name)
            .bind(device_type)
            .execute(pool)
            .await?;
        }
        Kind::OutflowTemplate => {
            sqlx::query(
                "INSERT INTO dcim_coolingoutflowtemplate \
                 (id,name,label,type,device_type_id,description) \
                 VALUES ($1,$2,'','uqd',$3,'')",
            )
            .bind(id)
            .bind(&name)
            .bind(device_type)
            .execute(pool)
            .await?;
        }
    }
    Ok(id)
}

fn kind_filter_query(kind: Kind, fixture: &ReadFixture) -> String {
    match kind {
        Kind::Source => format!("site_id={}&type=chiller", fixture.site_a),
        Kind::Feed => format!("cooling_source_id={}&status=active", fixture.source_a),
        Kind::Intake => format!("device_id={}&type=uqd", fixture.device_a),
        Kind::Outflow => format!("device_id={}", fixture.device_a),
        Kind::IntakeTemplate | Kind::OutflowTemplate => {
            format!("device_type_id={}", fixture.device_type_a)
        }
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cooling_and_bundles_read_scope_search_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_coolingbundle", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_a, _) = common::seed_device(&pool, &format!("p368cool-r-{suffix}-a")).await?;
    let (device_b, _) = common::seed_device(&pool, &format!("p368cool-r-{suffix}-b")).await?;
    let site_a = seed_site(&pool, &format!("p368cool-r-{suffix}-site-a")).await?;
    let site_b = seed_site(&pool, &format!("p368cool-r-{suffix}-site-b")).await?;
    let source_a =
        seed_cooling_source(&pool, site_a, &format!("p368cool-r-{suffix}-feed-a")).await?;
    let source_b =
        seed_cooling_source(&pool, site_b, &format!("p368cool-r-{suffix}-feed-b")).await?;
    let fixture = ReadFixture {
        site_a,
        site_b,
        device_a,
        device_b,
        device_type_a: device_type_of(&pool, device_a).await?,
        device_type_b: device_type_of(&pool, device_b).await?,
        source_a,
        source_b,
    };

    let mut rows: Vec<(Kind, Uuid, Uuid, Uuid, String)> = Vec::new();
    for kind in Kind::ALL {
        let namespace = format!("pip368rb{}-{suffix}", kind.table());
        let row_a = seed_kind_row(&pool, kind, &fixture, &namespace, Slot::A).await?;
        let row_b = seed_kind_row(&pool, kind, &fixture, &namespace, Slot::B).await?;
        let row_hidden = seed_kind_row(&pool, kind, &fixture, &namespace, Slot::Hidden).await?;
        rows.push((kind, row_a, row_b, row_hidden, namespace));
    }
    let bundle_namespace = format!("pip368rbbundle-{suffix}");
    let bundle_a = seed_cable_bundle(&pool, &format!("{bundle_namespace}-a")).await?;
    let bundle_b = seed_cable_bundle(&pool, &format!("{bundle_namespace}-b")).await?;
    let bundle_hidden = seed_cable_bundle(&pool, &format!("{bundle_namespace}-hidden")).await?;

    let mut granted: Vec<Uuid> = rows.iter().flat_map(|(_, a, b, _, _)| [*a, *b]).collect();
    granted.extend([bundle_a, bundle_b]);
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-cool-r").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 cooling rows {reader}"), &granted),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    for (kind, row_a, row_b, row_hidden, namespace) in &rows {
        // Scoped page and total.
        let (status, page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100", kind.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{} list", kind.path());
        assert_eq!(
            response_keys(&page),
            vec![
                "items".to_string(),
                "limit".to_string(),
                "offset".to_string(),
                "total".to_string()
            ],
            "{}: the list envelope keeps its keys",
            kind.path()
        );
        assert_eq!(total(&page), 2, "{}: only granted rows count", kind.path());
        let mut ids = item_ids(&page);
        ids.sort();
        let mut expected = vec![row_a.to_string(), row_b.to_string()];
        expected.sort();
        assert_eq!(ids, expected, "{}: granted rows only", kind.path());
        assert!(
            !item_ids(&page)
                .iter()
                .any(|id| id == &row_hidden.to_string()),
            "{}: a row outside the predicate is absent",
            kind.path()
        );

        // Search stays inside the visible set.
        let (status, searched) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100&search={namespace}", kind.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            total(&searched),
            2,
            "{}: a hidden row is not searchable",
            kind.path()
        );

        // Filters stay inside the same visible set.
        let filter = kind_filter_query(*kind, &fixture);
        let (status, filtered) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100&{filter}", kind.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{} filter {filter}", kind.path());
        assert_eq!(
            total(&filtered),
            1,
            "{}: the filter cannot reach a hidden row",
            kind.path()
        );
        assert_eq!(item_ids(&filtered), vec![row_a.to_string()]);

        // Ordering and pagination share the visible set and its total.
        let (status, first_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=1&offset=0&sort=name&order=asc", kind.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&first_page), vec![row_a.to_string()]);
        let (status, second_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=1&offset=1&sort=name&order=asc", kind.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&second_page), vec![row_b.to_string()]);
        assert_eq!(total(&second_page), 2);
        let (status, empty_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=2&offset=2&sort=name&order=asc", kind.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            total(&empty_page),
            2,
            "{}: the empty-offset fallback keeps the scoped total",
            kind.path()
        );

        // Detail: the exact payload shape and no stored document key.
        let (status, detail) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}/{}", kind.path(), row_a),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response_keys(&detail),
            expected_keys(kind.keys()),
            "{}: single-object keys",
            kind.path()
        );
        assert!(!detail.to_string().contains("pip368_secret_marker"));
        assert!(!detail.to_string().contains("must-not-leak"));
        if !kind.keys().contains(&"custom_fields") {
            assert!(detail.get("custom_field_data").is_none());
        }
        let (status, _) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}/{}", kind.path(), row_hidden),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{}: a hidden row is indistinguishable from a missing one",
            kind.path()
        );
    }

    // Cable bundles: page, search, ordering, exact payload and hidden detail.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLE_BUNDLE_PATH}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2);
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![bundle_a.to_string(), bundle_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLE_BUNDLE_PATH}?limit=100&search={bundle_namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&searched), 2);
    let (status, sorted) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLE_BUNDLE_PATH}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&sorted), vec![bundle_a.to_string()]);
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLE_BUNDLE_PATH}/{bundle_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys(CABLE_BUNDLE_KEYS));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{CABLE_BUNDLE_PATH}/{bundle_hidden}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page and a 404 detail.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-cool-r-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    for path in [Kind::Source.path(), CABLE_BUNDLE_PATH] {
        let (status, _) = request(
            &harness.app,
            &outsider_cookie,
            "GET",
            &format!("{path}?limit=10"),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{path}: no Inventory read grant"
        );
    }
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{}/{}", Kind::Source.path(), rows[0].1),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-cool-r-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 cooling empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{}?limit=10", Kind::Intake.path()),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_page), 0);
    assert_eq!(item_ids(&empty_page), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{}/{}", Kind::Intake.path(), rows[2].1),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the visible rows to its own Inventory scope.
    for (path, row) in [
        (Kind::Source.path(), rows[0].1),
        (CABLE_BUNDLE_PATH, bundle_a),
    ] {
        let (status, token_body) = request(
            &harness.app,
            &reader_cookie,
            "POST",
            "/api/v1/user/settings/api-tokens",
            Some(json!({
                "name": format!("pip368 cooling token {path} {suffix}"),
                "scopes": [
                    {"action": "read", "resource_type": "inventory",
                     "resource_pattern": format!("inventory:{row}")},
                ],
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "token created");
        let bearer = token_body["token_value"]
            .as_str()
            .ok_or("token value")?
            .to_owned();
        let (status, bytes) = common::request_with_auth(
            &harness.app,
            "GET",
            &format!("{path}?limit=100"),
            None,
            None,
            Some(bearer.as_str()),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let scoped: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(
            total(&scoped),
            1,
            "{path}: the token ceiling selects one row"
        );
        assert_eq!(item_ids(&scoped), vec![row.to_string()]);
        let other = if path == CABLE_BUNDLE_PATH {
            bundle_b
        } else {
            rows[0].2
        };
        let (status, bytes) = common::request_with_auth(
            &harness.app,
            "GET",
            &format!("{path}/{other}"),
            None,
            None,
            Some(bearer.as_str()),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{path}: a row outside the token scope is hidden"
        );
        assert!(!bytes.is_empty());
    }

    // A token without an Inventory read scope reaches no row.
    let (scopeless, scopeless_name) = seed_restricted_user(&pool, "pip368-cool-r-scope").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            scopeless,
            &format!("pip368 cooling scopeless {scopeless}"),
            &["READ", "CREATE"],
            &[],
        ),
    )
    .await?;
    let scopeless_cookie = login(&harness.app, &scopeless_name).await?;
    let (status, token_body) = request(
        &harness.app,
        &scopeless_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 cooling no-read {suffix}"),
            "scopes": [
                {"action": "create", "resource_type": "inventory", "resource_pattern": "*"},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let no_read_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    for path in [
        format!("{}?limit=10", Kind::Source.path()),
        format!("{}/{}", Kind::Source.path(), rows[0].1),
    ] {
        let (status, _) = common::request_with_auth(
            &harness.app,
            "GET",
            &path,
            None,
            None,
            Some(no_read_bearer.as_str()),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{path}: a token without an Inventory read scope is refused"
        );
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cooling_and_bundles_writer_authority_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_coolingbundle", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let (device_visible, _) = common::seed_device(&pool, &format!("p368cool-w-{suffix}-v")).await?;
    let (device_hidden, _) = common::seed_device(&pool, &format!("p368cool-w-{suffix}-h")).await?;
    let (module_visible, module_type_visible) =
        seed_module(&pool, device_visible, &format!("p368cool-w-{suffix}")).await?;
    let (module_hidden, module_type_hidden) =
        seed_module(&pool, device_visible, &format!("p368cool-w-{suffix}-h")).await?;

    let site_visible = seed_site(&pool, &format!("p368cool-w-{suffix}-site-v")).await?;
    let site_hidden = seed_site(&pool, &format!("p368cool-w-{suffix}-site-h")).await?;
    let site_other = seed_site(&pool, &format!("p368cool-w-{suffix}-site-o")).await?;
    let site_third = seed_site(&pool, &format!("p368cool-w-{suffix}-site-t")).await?;
    let location_visible =
        seed_location(&pool, site_visible, &format!("p368cool-w-{suffix}-loc-v")).await?;
    let location_hidden =
        seed_location(&pool, site_hidden, &format!("p368cool-w-{suffix}-loc-h")).await?;
    let rack_visible =
        seed_rack(&pool, site_visible, &format!("p368cool-w-{suffix}-rack-v")).await?;
    let rack_hidden = seed_rack(&pool, site_hidden, &format!("p368cool-w-{suffix}-rack-h")).await?;
    let tenant_visible = seed_tenant(&pool, &format!("p368cool-w-{suffix}-tenant-v")).await?;
    let tenant_hidden = seed_tenant(&pool, &format!("p368cool-w-{suffix}-tenant-h")).await?;
    let device_type_visible = device_type_of(&pool, device_visible).await?;
    let device_type_hidden = device_type_of(&pool, device_hidden).await?;
    let source_visible =
        seed_cooling_source(&pool, site_visible, &format!("p368cool-w-{suffix}-src-v")).await?;
    let intake_hidden = seed_cooling_intake(
        &pool,
        device_visible,
        &format!("p368cool-w-{suffix}-intake-h"),
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-cool-w").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cooling w actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the visible references are readable; the writer has no row Read grant,
    // so update and delete prove mutation-only authority.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 cooling w refs {writer}"),
            &[
                site_visible,
                location_visible,
                rack_visible,
                tenant_visible,
                device_visible,
                module_visible,
                module_type_visible,
                device_type_visible,
                source_visible,
            ],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-cool-w-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // Source: an unreadable Site or Location refuses the create and stores
    // nothing.
    let denied_site_name = format!("p368cool-w-{suffix}-src-denied-site");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Source.path(),
        Some(json!({
            "name": denied_site_name,
            "type": "chiller",
            "site_id": site_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Site refuses the create"
    );
    assert_eq!(
        count_named(&pool, Kind::Source.table(), &denied_site_name).await?,
        0
    );

    let denied_location_name = format!("p368cool-w-{suffix}-src-denied-loc");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Source.path(),
        Some(json!({
            "name": denied_location_name,
            "type": "chiller",
            "site_id": site_visible.to_string(),
            "location_id": location_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Location refuses the create"
    );
    assert_eq!(
        count_named(&pool, Kind::Source.table(), &denied_location_name).await?,
        0
    );

    // Authorized create: the stored echo, the defaults and no stored document.
    let created_source_name = format!("p368cool-w-{suffix}-src-new");
    let (status, created_source) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Source.path(),
        Some(json!({
            "name": created_source_name,
            "type": "chiller",
            "site_id": site_visible.to_string(),
            "location_id": location_visible.to_string(),
            "custom_fields": {},
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized create: {created_source}"
    );
    assert_eq!(
        response_keys(&created_source),
        expected_keys(Kind::Source.keys())
    );
    assert_eq!(created_source["site_id"], json!(site_visible.to_string()));
    assert_eq!(
        created_source["location_id"],
        json!(location_visible.to_string())
    );
    assert_eq!(created_source["status"], json!("active"));
    assert_eq!(created_source["coolingfeed_count"], json!(0));
    assert_eq!(created_source["custom_fields"], json!({}));
    let created_source_id = Uuid::parse_str(created_source["id"].as_str().ok_or("created id")?)?;
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{}/{}", Kind::Source.path(), created_source_id),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        detail, created_source,
        "the writer echo is the stored detail"
    );

    // Granting the Read on the same reference turns the same create into a
    // success with a stored echo.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 cooling w granted site {writer}"),
            &[site_hidden],
        ),
    )
    .await?;
    let granted_source_name = format!("p368cool-w-{suffix}-src-granted");
    let (status, granted_source) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Source.path(),
        Some(json!({
            "name": granted_source_name,
            "type": "chiller",
            "site_id": site_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the granted reference is accepted: {granted_source}"
    );
    assert_eq!(granted_source["site_id"], json!(site_hidden.to_string()));
    assert_eq!(
        count_named(&pool, Kind::Source.table(), &granted_source_name).await?,
        1
    );

    // Feed: the cooling source, rack and tenant are all read-authorized.
    let denied_feed_name = format!("p368cool-w-{suffix}-feed-denied");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Feed.path(),
        Some(json!({
            "name": denied_feed_name,
            "cooling_source_id": source_visible.to_string(),
            "rack_id": rack_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "an unreadable Rack refuses");
    assert_eq!(
        count_named(&pool, Kind::Feed.table(), &denied_feed_name).await?,
        0
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Feed.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-feed-denied-tenant"),
            "cooling_source_id": source_visible.to_string(),
            "tenant_id": tenant_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Tenant refuses"
    );
    let (status, created_feed) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Feed.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-feed-new"),
            "cooling_source_id": source_visible.to_string(),
            "rack_id": rack_visible.to_string(),
            "tenant_id": tenant_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized feed: {created_feed}"
    );
    assert_eq!(
        response_keys(&created_feed),
        expected_keys(Kind::Feed.keys())
    );
    assert_eq!(
        created_feed["cooling_source_id"],
        json!(source_visible.to_string())
    );
    assert_eq!(created_feed["rack_id"], json!(rack_visible.to_string()));
    assert_eq!(created_feed["tenant_id"], json!(tenant_visible.to_string()));
    assert_eq!(created_feed["status"], json!("active"));

    // Intake/outflow: the device, module and cooling counterpart are read.
    let denied_intake_name = format!("p368cool-w-{suffix}-intake-denied");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Intake.path(),
        Some(json!({
            "name": denied_intake_name,
            "device_id": device_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Device refuses"
    );
    assert_eq!(
        count_named(&pool, Kind::Intake.table(), &denied_intake_name).await?,
        0
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Intake.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-intake-denied-module"),
            "device_id": device_visible.to_string(),
            "module_id": module_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Module refuses"
    );
    let (status, created_intake) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Intake.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-intake-new"),
            "device_id": device_visible.to_string(),
            "module_id": module_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized intake: {created_intake}"
    );
    assert_eq!(
        response_keys(&created_intake),
        expected_keys(Kind::Intake.keys())
    );
    assert_eq!(
        created_intake["device_id"],
        json!(device_visible.to_string())
    );
    assert_eq!(
        created_intake["module_id"],
        json!(module_visible.to_string())
    );

    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Outflow.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-outflow-denied"),
            "device_id": device_visible.to_string(),
            "cooling_intake_id": intake_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable cooling counterpart refuses"
    );
    let (status, created_outflow) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::Outflow.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-outflow-new"),
            "device_id": device_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized outflow: {created_outflow}"
    );
    assert_eq!(
        response_keys(&created_outflow),
        expected_keys(Kind::Outflow.keys())
    );

    // Templates: exactly one type is attached and it is read-authorized.
    for (kind, denied_type) in [
        (Kind::IntakeTemplate, device_type_hidden),
        (Kind::OutflowTemplate, device_type_hidden),
    ] {
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            kind.path(),
            Some(json!({
                "name": format!("p368cool-w-{suffix}-{}-denied", kind.table()),
                "device_type_id": denied_type.to_string(),
            })),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{}: an unreadable DeviceType refuses",
            kind.path()
        );
        let (status, created) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            kind.path(),
            Some(json!({
                "name": format!("p368cool-w-{suffix}-{}-new", kind.table()),
                "device_type_id": device_type_visible.to_string(),
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{}: {created}", kind.path());
        assert_eq!(response_keys(&created), expected_keys(kind.keys()));
        assert_eq!(
            created["device_type_id"],
            json!(device_type_visible.to_string())
        );
    }
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::IntakeTemplate.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-intake-template-denied-module"),
            "module_type_id": module_type_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable ModuleType refuses"
    );
    let (status, created_template) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        Kind::IntakeTemplate.path(),
        Some(json!({
            "name": format!("p368cool-w-{suffix}-intake-template-module"),
            "module_type_id": module_type_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "module-type template: {created_template}"
    );
    assert_eq!(
        created_template["module_type_id"],
        json!(module_type_visible.to_string())
    );

    // Only changed references are read: an unchanged unreadable parent does not
    // block an unrelated update, while moving the row to an unreadable one does.
    let parent_denied_source = seed_cooling_source(
        &pool,
        site_third,
        &format!("p368cool-w-{suffix}-src-parent"),
    )
    .await?;
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", Kind::Source.path(), parent_denied_source),
        Some(json!({"description": "unchanged-parent"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged unreadable parent is not re-read: {updated}"
    );
    assert_eq!(updated["description"], json!("unchanged-parent"));
    assert_eq!(updated["site_id"], json!(site_third.to_string()));
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{}/{}", Kind::Source.path(), parent_denied_source),
        Some(json!({"site_id": site_other.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "moving to an unreadable Site is refused"
    );
    let stored_site: Uuid =
        sqlx::query_scalar("SELECT site_id FROM dcim_coolingsource WHERE id=$1")
            .bind(parent_denied_source)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_site, site_third,
        "the refused update changed nothing"
    );

    // Update and Delete are action-only: no Read grant, no GET, but PUT and
    // DELETE are authorized by their own action.
    let (mutation_only, mutation_only_name) =
        seed_restricted_user(&pool, "pip368-cool-w-mut").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            mutation_only,
            &format!("pip368 cooling mutation only {mutation_only}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    let mutation_only_cookie = login(&harness.app, &mutation_only_name).await?;
    let update_row = seed_cooling_source(
        &pool,
        site_visible,
        &format!("p368cool-w-{suffix}-action-update"),
    )
    .await?;
    let delete_row = seed_cooling_source(
        &pool,
        site_visible,
        &format!("p368cool-w-{suffix}-action-delete"),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &mutation_only_cookie,
        "GET",
        &format!("{}?limit=10", Kind::Source.path()),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Read grant on the list");
    let (status, _) = request(
        &harness.app,
        &mutation_only_cookie,
        "GET",
        &format!("{}/{}", Kind::Source.path(), update_row),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Read grant on the detail");
    let (status, updated) = request(
        &harness.app,
        &mutation_only_cookie,
        "PUT",
        &format!("{}/{}", Kind::Source.path(), update_row),
        Some(json!({"description": "mutation-only-update"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "Update needs its own action: {updated}"
    );
    assert_eq!(updated["description"], json!("mutation-only-update"));
    // A patch that restates the stored Site in uppercase UUID text is still an
    // unchanged reference: the caller holds no Site Read, yet the update succeeds
    // and the stored identity is unchanged.
    let (status, uppercase) = request(
        &harness.app,
        &mutation_only_cookie,
        "PUT",
        &format!("{}/{}", Kind::Source.path(), update_row),
        Some(json!({
            "site_id": site_visible.to_string().to_uppercase(),
            "description": "uppercase-unchanged-site",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "uppercase unchanged Site is not re-read: {uppercase}"
    );
    assert_eq!(uppercase["site_id"], json!(site_visible.to_string()));
    assert_eq!(uppercase["description"], json!("uppercase-unchanged-site"));
    let stored_site: Uuid =
        sqlx::query_scalar("SELECT site_id FROM dcim_coolingsource WHERE id=$1")
            .bind(update_row)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_site, site_visible,
        "the stored identity is unchanged"
    );
    let (status, _) = request(
        &harness.app,
        &mutation_only_cookie,
        "DELETE",
        &format!("{}/{}", Kind::Source.path(), delete_row),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "Delete needs its own action"
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM dcim_coolingsource WHERE id=$1")
            .bind(delete_row)
            .fetch_one(&pool)
            .await?,
        0
    );
    let (status, _) = request(
        &harness.app,
        &mutation_only_cookie,
        "PUT",
        &format!("{}/{}", Kind::Source.path(), Uuid::now_v7()),
        Some(json!({"description": "missing"})),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cable bundles: exact echo and the batch/savepoint bulk contract.
    let created_bundle_name = format!("p368cool-w-{suffix}-bundle-new");
    let (status, created_bundle) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        CABLE_BUNDLE_PATH,
        Some(json!({"name": created_bundle_name, "description": "created"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "authorized bundle create: {created_bundle}"
    );
    assert_eq!(
        response_keys(&created_bundle),
        expected_keys(CABLE_BUNDLE_KEYS)
    );
    assert_eq!(created_bundle["custom_fields"], json!({}));
    assert_eq!(created_bundle["tags"], json!([]));
    let created_bundle_id = Uuid::parse_str(created_bundle["id"].as_str().ok_or("bundle id")?)?;
    let (status, bundle_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CABLE_BUNDLE_PATH}/{created_bundle_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        bundle_detail, created_bundle,
        "the echo is the stored detail"
    );

    let bulk_prefix = format!("p368cool-w-{suffix}-bulk");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    // The duplicate reuses the name created above, so the item fails inside the
    // batch transaction instead of during payload extraction.
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{CABLE_BUNDLE_PATH}/bulk"),
        Some(json!({
            "items": [
                {"name": bulk_ok_1, "description": "one"},
                {"name": created_bundle_name},
                {"name": bulk_ok_2, "tags": []},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(count_named(&pool, CABLE_BUNDLE_TABLE, &bulk_ok_1).await?, 1);
    assert_eq!(count_named(&pool, CABLE_BUNDLE_TABLE, &bulk_ok_2).await?, 1);
    assert_eq!(
        count_named(&pool, CABLE_BUNDLE_TABLE, &created_bundle_name).await?,
        1,
        "the refused duplicate left no partial row"
    );

    // A caller without Create authority writes nothing; the envelope stays
    // per-item.
    let no_create_name = format!("p368cool-w-{suffix}-bundle-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{CABLE_BUNDLE_PATH}/bulk"),
        Some(json!({"items": [{"name": no_create_name}]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the batch keeps its per-item envelope: {no_create_bulk}"
    );
    assert_eq!(no_create_bulk["created"].as_array().map(Vec::len), Some(0));
    assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        count_named(&pool, CABLE_BUNDLE_TABLE, &no_create_name).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn cooling_update_lock_wait_narrowed_token_denies_and_keeps_row() -> TestResult {
    let harness = isolated_app::harness("pip368_coolingbundle", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let site = seed_site(&pool, &format!("p368cool-lock-{suffix}-site")).await?;
    let row = seed_cooling_source(&pool, site, &format!("p368cool-lock-{suffix}-src")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-cool-lock").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 cooling lock update {writer}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 cooling wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "wait token created");
    let waiting_bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let waiting_token_id = Uuid::parse_str(waiting_bearer.split('_').nth(1).ok_or("token id")?)?;

    let description_before: String =
        sqlx::query_scalar("SELECT description FROM dcim_coolingsource WHERE id=$1")
            .bind(row)
            .fetch_one(&pool)
            .await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({"description": format!("must-not-persist-{suffix}")}).to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{}/{}", Kind::Source.path(), row))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {waiting_bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let waiting_now: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&pool)
            .await?;
            if waiting_now {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(waiting_token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the update scope is removed while it waits");
    holder.commit().await?;
    let response = match tokio::time::timeout(std::time::Duration::from_secs(20), waiting).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let denial_status = response.status();
    let denial_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&denial_bytes)?;
    assert_eq!(
        denial_status,
        StatusCode::FORBIDDEN,
        "the active token lost Update and is refused"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not an auth or validation failure"
    );
    let description_after: String =
        sqlx::query_scalar("SELECT description FROM dcim_coolingsource WHERE id=$1")
            .bind(row)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        description_after, description_before,
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
