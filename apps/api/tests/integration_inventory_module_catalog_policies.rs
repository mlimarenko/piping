//! PIP-368: the module catalog — module types (`dcim.moduletype`), module bay
//! types (`dcim.modulebaytype`) and module type profiles
//! (`dcim.moduletypeprofile`) — is read through the caller's typed Inventory row
//! predicate and written through the transaction-bound mutation port.
//!
//! All three classes are registered coarse public types with no explicit policy
//! row, so the closed projection is the `object_type` discriminator plus the row
//! identity: a reference needs only its coarse Inventory `Read`, and no typed
//! facet column is representable.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached Manufacturer, Profile,
//! category and owner Reads, locked Update/Delete with only the changed
//! references re-read, a post-replay stored echo, and the batch/savepoint bulk
//! contract.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const POLICIES: &str = "/api/v1/admin/access-control/policies";
const MODULE_TYPES: &str = "/api/v1/inventory/module-types";
const BAY_TYPES: &str = "/api/v1/inventory/module-bay-types";
const PROFILES: &str = "/api/v1/inventory/module-type-profiles";

/// One catalog family. `path` is a trusted compile-time constant selected from
/// this list, never request input.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Catalog {
    ModuleType,
    BayType,
    Profile,
}

impl Catalog {
    const ALL: [Catalog; 3] = [Catalog::ModuleType, Catalog::BayType, Catalog::Profile];

    fn path(self) -> &'static str {
        match self {
            Self::ModuleType => MODULE_TYPES,
            Self::BayType => BAY_TYPES,
            Self::Profile => PROFILES,
        }
    }

    fn table(self) -> &'static str {
        match self {
            Self::ModuleType => "dcim_moduletype",
            Self::BayType => "dcim_modulebaytype",
            Self::Profile => "dcim_moduletypeprofile",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ModuleType => "module_type",
            Self::BayType => "module_bay_type",
            Self::Profile => "module_type_profile",
        }
    }

    /// The sorted single-object payload keys. The coarse response carries every
    /// struct field, so an unexpected null or an omitted key fails here.
    fn item_keys(self) -> Vec<String> {
        let keys = match self {
            Self::ModuleType => [
                "airflow",
                "attribute_data",
                "comments",
                "cooling_intake_template_count",
                "cooling_method",
                "cooling_outflow_template_count",
                "custom_fields",
                "description",
                "end_of_life",
                "id",
                "manufacturer_id",
                "model",
                "module_bay_types",
                "part_number",
                "profile_id",
                "weight",
                "weight_unit",
            ]
            .as_slice(),
            Self::BayType => [
                "color",
                "comments",
                "created",
                "custom_fields",
                "description",
                "external_id",
                "id",
                "last_updated",
                "manufacturer_id",
                "name",
                "owner_id",
                "piping_synced_at",
                "slug",
                "tags",
            ]
            .as_slice(),
            Self::Profile => [
                "comments",
                "created",
                "custom_fields",
                "description",
                "id",
                "last_updated",
                "name",
                "owner_id",
                "schema",
                "tags",
            ]
            .as_slice(),
        };
        let mut keys: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
        keys.sort();
        keys
    }

    /// The column the page orders by, and the searchable display field a seeded
    /// row carries the test namespace in.
    fn sort(self) -> &'static str {
        match self {
            Self::ModuleType => "model",
            Self::BayType | Self::Profile => "name",
        }
    }

    /// The supported foreign-key filter of this family.
    fn filter_param(self) -> &'static str {
        match self {
            Self::ModuleType | Self::BayType => "manufacturer_id",
            Self::Profile => "owner_id",
        }
    }
}

/// `family.table` is one of the trusted constants above, never request input, so
/// the audited dynamic SQL is safe.
fn family_sql(sql: String) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(sql)
}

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

async fn request_bearer(
    app: &Router,
    bearer: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), None, Some(bearer))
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

async fn seed_manufacturer(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-mfr-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_owner(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO users_owner (id, name, description) VALUES ($1, $2, '')")
        .bind(id)
        .bind(format!("{prefix}-owner-{}", unique_suffix()))
        .execute(pool)
        .await?;
    Ok(id)
}

async fn seed_tag(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tag-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO inventory_tag (id, name, slug, color, description, weight) \
         VALUES ($1, $2, $3, '9e9e9e', '', 0)",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real profile row. `schema` is null so it validates nothing by accident.
async fn seed_profile(pool: &PgPool, name: &str, owner: Option<Uuid>) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_moduletypeprofile \
         (id, custom_field_data, description, comments, name, schema, owner_id) \
         VALUES ($1, '{}'::jsonb, '', '', $2, NULL, $3)",
    )
    .bind(id)
    .bind(name)
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_bay_type(pool: &PgPool, name: &str, manufacturer: Option<Uuid>) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_modulebaytype \
         (id, custom_field_data, name, slug, manufacturer_id, color, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, $3, '9e9e9e', '', '')",
    )
    .bind(id)
    .bind(name)
    .bind(manufacturer)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_module_type(
    pool: &PgPool,
    model: &str,
    manufacturer: Uuid,
    profile: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_moduletype \
         (id, custom_field_data, model, part_number, comments, manufacturer_id, description, \
          module_count, profile_id) \
         VALUES ($1, '{}'::jsonb, $2, '', '', $3, '', 0, $4)",
    )
    .bind(id)
    .bind(model)
    .bind(manufacturer)
    .bind(profile)
    .execute(pool)
    .await?;
    Ok(id)
}

/// The stored compatibility categories of one module type, in the edge table's
/// own `modulebaytype_id` order.
async fn stored_categories(pool: &PgPool, module_type: Uuid) -> TestResult<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT modulebaytype_id FROM dcim_moduletype_module_bay_types \
         WHERE moduletype_id = $1 ORDER BY modulebaytype_id",
    )
    .bind(module_type)
    .fetch_all(pool)
    .await?)
}

/// Store the compatibility-category edges of one module type directly.
async fn store_categories(pool: &PgPool, module_type: Uuid, ids: &[Uuid]) -> TestResult {
    for id in ids {
        sqlx::query(
            "INSERT INTO dcim_moduletype_module_bay_types (moduletype_id, modulebaytype_id) \
             VALUES ($1, $2)",
        )
        .bind(module_type)
        .bind(*id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The echoed `module_bay_types` of a payload as a sorted id set.
fn echoed_categories(body: &Value) -> Vec<Uuid> {
    let mut ids: Vec<Uuid> = body["module_bay_types"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|id| id.as_str().and_then(|raw| Uuid::parse_str(raw).ok()))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

fn sorted_ids(mut ids: Vec<Uuid>) -> Vec<Uuid> {
    ids.sort();
    ids
}

async fn count_named(pool: &PgPool, catalog: Catalog, column: &str, name: &str) -> TestResult<i64> {
    let sql = format!(
        "SELECT count(*) FROM {} WHERE {} = $1",
        catalog.table(),
        column
    );
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(name)
        .fetch_one(pool)
        .await?)
}

async fn count_prefix(
    pool: &PgPool,
    catalog: Catalog,
    column: &str,
    prefix: &str,
) -> TestResult<i64> {
    let sql = format!(
        "SELECT count(*) FROM {} WHERE {} LIKE $1",
        catalog.table(),
        column
    );
    Ok(sqlx::query_scalar(family_sql(sql))
        .bind(format!("{prefix}%"))
        .fetch_one(pool)
        .await?)
}

/// One catalog page grant: two visible rows and one hidden row that shares the
/// visible row's filter value, so a filtered page cannot pass on luck.
struct FamilyRows {
    catalog: Catalog,
    visible_a: Uuid,
    visible_b: Uuid,
    hidden: Uuid,
    filter_value: Uuid,
    namespace: String,
}

async fn seed_family_rows(
    pool: &PgPool,
    catalog: Catalog,
    suffix: &str,
    filter_value: Uuid,
    other_filter_value: Uuid,
) -> TestResult<FamilyRows> {
    let namespace = format!("pip368mc{}-{suffix}", catalog.label());
    let (visible_a, visible_b, hidden) = match catalog {
        Catalog::ModuleType => (
            seed_module_type(pool, &format!("{namespace}-a"), filter_value, None).await?,
            seed_module_type(pool, &format!("{namespace}-b"), other_filter_value, None).await?,
            seed_module_type(pool, &format!("{namespace}-hidden"), filter_value, None).await?,
        ),
        Catalog::BayType => (
            seed_bay_type(pool, &format!("{namespace}-a"), Some(filter_value)).await?,
            seed_bay_type(pool, &format!("{namespace}-b"), Some(other_filter_value)).await?,
            seed_bay_type(pool, &format!("{namespace}-hidden"), Some(filter_value)).await?,
        ),
        Catalog::Profile => (
            seed_profile(pool, &format!("{namespace}-a"), Some(filter_value)).await?,
            seed_profile(pool, &format!("{namespace}-b"), Some(other_filter_value)).await?,
            seed_profile(pool, &format!("{namespace}-hidden"), Some(filter_value)).await?,
        ),
    };
    Ok(FamilyRows {
        catalog,
        visible_a,
        visible_b,
        hidden,
        filter_value,
        namespace,
    })
}

async fn create_text_field(
    harness: &isolated_app::Harness,
    app_label: &str,
    model: &str,
    field: &str,
) -> TestResult<()> {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(&pool)
    .await?;
    harness
        .state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.to_owned(),
            label: field.to_owned(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret: false,
            default_value: None,
            weight: 100,
            validation_minimum: None,
            validation_maximum: None,
            validation_regex: String::new(),
            validation_schema: None,
            choice_set_id: None,
            related_object_type_id: None,
            related_object_filter: None,
            ui_visible: UiVisible::Always,
            ui_editable: UiEditable::Yes,
            is_cloneable: false,
            search_weight: 1000,
            filter_logic: FilterLogic::Loose,
            object_types: vec![content_type_id],
            applicability: Default::default(),
        })
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_catalog_families_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let manufacturer_shared = seed_manufacturer(&pool, &format!("p368mcr-{suffix}-s")).await?;
    let manufacturer_other = seed_manufacturer(&pool, &format!("p368mcr-{suffix}-o")).await?;
    let owner_shared = seed_owner(&pool, &format!("p368mcr-{suffix}-s")).await?;
    let owner_other = seed_owner(&pool, &format!("p368mcr-{suffix}-o")).await?;

    let mut families = Vec::new();
    for catalog in Catalog::ALL {
        let (shared, other) = match catalog {
            Catalog::ModuleType | Catalog::BayType => (manufacturer_shared, manufacturer_other),
            Catalog::Profile => (owner_shared, owner_other),
        };
        families.push(seed_family_rows(&pool, catalog, &suffix, shared, other).await?);
    }

    let granted: Vec<Uuid> = families
        .iter()
        .flat_map(|family| [family.visible_a, family.visible_b])
        .collect();
    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-mcr").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(reader, &format!("pip368 mcr rows {reader}"), &granted),
    )
    .await?;
    // A non-Inventory capability the reader really holds, so a token can request
    // a scope that excludes Inventory.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &read_policy(
            reader,
            &format!("pip368 mcr ct {reader}"),
            &["connection_target"],
            vec!["*".to_string()],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    for family in &families {
        let catalog = family.catalog;
        // Scoped page and total.
        let (status, page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100", catalog.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            total(&page),
            2,
            "{}: only the granted rows count: {page}",
            catalog.label()
        );
        let mut ids = item_ids(&page);
        ids.sort();
        let mut expected = vec![family.visible_a.to_string(), family.visible_b.to_string()];
        expected.sort();
        assert_eq!(ids, expected);
        assert_eq!(
            response_keys(&page),
            vec![
                "items".to_string(),
                "limit".to_string(),
                "offset".to_string(),
                "total".to_string()
            ],
            "{}: the list envelope keys are fixed",
            catalog.label()
        );
        assert!(
            !item_ids(&page)
                .iter()
                .any(|id| id == &family.hidden.to_string()),
            "{}: a row outside the predicate is absent",
            catalog.label()
        );

        // Search stays inside the visible set and covers only display columns.
        let (status, searched) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=100&search={}", catalog.path(), family.namespace),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            total(&searched),
            2,
            "{}: a hidden row is not searchable: {searched}",
            catalog.label()
        );

        // The supported foreign-key filter stays inside the same visible set.
        let (status, filtered) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!(
                "{}?limit=100&{}={}",
                catalog.path(),
                catalog.filter_param(),
                family.filter_value
            ),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            total(&filtered),
            1,
            "{}: only the granted row with the filtered key: {filtered}",
            catalog.label()
        );
        assert_eq!(item_ids(&filtered), vec![family.visible_a.to_string()]);

        // Ordering and pagination share the visible set and its total.
        let sort = catalog.sort();
        let (status, first_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=1&offset=0&sort={sort}&order=asc", catalog.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&first_page), vec![family.visible_a.to_string()]);
        let (status, second_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=1&offset=1&sort={sort}&order=asc", catalog.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(item_ids(&second_page), vec![family.visible_b.to_string()]);
        assert_eq!(total(&second_page), 2);
        let (status, empty_page) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}?limit=2&offset=2&sort={sort}&order=asc", catalog.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            total(&empty_page),
            2,
            "{}: the empty-offset fallback keeps the scoped total: {empty_page}",
            catalog.label()
        );

        // Detail: exact payload shape.
        let (status, detail) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}/{}", catalog.path(), family.visible_a),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response_keys(&detail),
            catalog.item_keys(),
            "{}: the single-object payload keys are fixed",
            catalog.label()
        );
        let (status, _) = request(
            &harness.app,
            &reader_cookie,
            "GET",
            &format!("{}/{}", catalog.path(), family.hidden),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{}: a hidden row is indistinguishable from a missing one",
            catalog.label()
        );
    }

    // No applicable read grant is a refusal on list and detail; a granted-but-empty
    // scope is an empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-mcr-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    for family in &families {
        let catalog = family.catalog;
        let (status, _) = request(
            &harness.app,
            &outsider_cookie,
            "GET",
            &format!("{}?limit=10", catalog.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
        let (status, _) = request(
            &harness.app,
            &outsider_cookie,
            "GET",
            &format!("{}/{}", catalog.path(), family.visible_a),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    let (empty_user, empty_name) = seed_restricted_user(&pool, "pip368-mcr-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty_user,
            &format!("pip368 mcr empty {empty_user}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    for family in &families {
        let catalog = family.catalog;
        let (status, empty_page) = request(
            &harness.app,
            &empty_cookie,
            "GET",
            &format!("{}?limit=10", catalog.path()),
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
            &format!("{}/{}", catalog.path(), family.visible_a),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // A personal token narrows the rows of its active scopes; a token without an
    // Inventory scope cannot read the class at all.
    for family in &families {
        let catalog = family.catalog;
        let (status, token_body) = request(
            &harness.app,
            &reader_cookie,
            "POST",
            "/api/v1/user/settings/api-tokens",
            Some(json!({
                "name": format!("pip368 mcr token {} {suffix}", catalog.label()),
                "scopes": [
                    {"action": "read", "resource_type": "inventory",
                     "resource_pattern": format!("inventory:{}", family.visible_a)},
                ],
            })),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "token created");
        let bearer = token_body["token_value"]
            .as_str()
            .ok_or("token value")?
            .to_owned();
        let (status, scoped) = request_bearer(
            &harness.app,
            &bearer,
            "GET",
            &format!("{}?limit=100", catalog.path()),
            None,
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
        assert_eq!(item_ids(&scoped), vec![family.visible_a.to_string()]);
        let (status, _) = request_bearer(
            &harness.app,
            &bearer,
            "GET",
            &format!("{}/{}", catalog.path(), family.visible_b),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "a row outside the token scope is hidden"
        );
    }

    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 mcr no inventory scope {suffix}"),
            "scopes": [{"action": "read", "resource_type": "connection_target",
                        "resource_pattern": "*"}],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    for family in &families {
        let (status, _) = request_bearer(
            &harness.app,
            &bearer,
            "GET",
            &format!("{}?limit=10", family.catalog.path()),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{}: a token without the Inventory scope is refused",
            family.catalog.label()
        );
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_type_references_and_action_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_mt", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let manufacturer_visible = seed_manufacturer(&pool, &format!("p368mcmt-{suffix}-v")).await?;
    let manufacturer_hidden = seed_manufacturer(&pool, &format!("p368mcmt-{suffix}-h")).await?;
    let profile_visible =
        seed_profile(&pool, &format!("p368mcmt-{suffix}-profile-v"), None).await?;
    let profile_hidden = seed_profile(&pool, &format!("p368mcmt-{suffix}-profile-h"), None).await?;
    let bay_visible = seed_bay_type(
        &pool,
        &format!("p368mcmt-{suffix}-bay-v"),
        Some(manufacturer_visible),
    )
    .await?;
    let bay_hidden = seed_bay_type(
        &pool,
        &format!("p368mcmt-{suffix}-bay-h"),
        Some(manufacturer_visible),
    )
    .await?;
    let hidden_module_type = seed_module_type(
        &pool,
        &format!("p368mcmt-{suffix}-hidden-type"),
        manufacturer_hidden,
        None,
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-mcmt").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 mcmt actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mcmt refs {writer}"),
            &[manufacturer_visible, profile_visible, bay_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-mcmt-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // Update and Delete are action-only. The reference Read policy grants
    // Inventory Read on the referenced ids, which is not a Module type grant:
    // the list is a granted-empty page and the hidden type's detail is absent.
    let (status, page) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{MODULE_TYPES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the reference grant reaches the list"
    );
    assert_eq!(
        total(&page),
        0,
        "no module type row is inside the reference grant"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{MODULE_TYPES}/{hidden_module_type}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the hidden type is absent from the reference grant"
    );

    for (field, body) in [
        (
            "manufacturer_id",
            json!({
                "manufacturer_id": manufacturer_hidden.to_string(),
                "model": format!("p368mcmt-{suffix}-denied-mfr"),
            }),
        ),
        (
            "profile_id",
            json!({
                "manufacturer_id": manufacturer_visible.to_string(),
                "model": format!("p368mcmt-{suffix}-denied-profile"),
                "profile_id": profile_hidden.to_string(),
            }),
        ),
        (
            "module_bay_types",
            json!({
                "manufacturer_id": manufacturer_visible.to_string(),
                "model": format!("p368mcmt-{suffix}-denied-bay"),
                "module_bay_types": [bay_hidden.to_string()],
            }),
        ),
    ] {
        let model = body["model"].as_str().ok_or("model")?.to_string();
        let (status, _) = request(
            &harness.app,
            &writer_cookie,
            "POST",
            MODULE_TYPES,
            Some(body),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an unreadable {field} refuses the create"
        );
        assert_eq!(
            count_named(&pool, Catalog::ModuleType, "model", &model).await?,
            0,
            "an unreadable {field} stores nothing"
        );
    }

    // The same request succeeds once that reference is readable.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mcmt grant mfr {writer}"),
            &[manufacturer_hidden],
        ),
    )
    .await?;
    let granted_model = format!("p368mcmt-{suffix}-granted");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        MODULE_TYPES,
        Some(json!({
            "manufacturer_id": manufacturer_hidden.to_string(),
            "model": granted_model,
            "profile_id": profile_visible.to_string(),
            "module_bay_types": [bay_visible.to_string()],
            "cooling_method": "liquid",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), Catalog::ModuleType.item_keys());
    assert_eq!(
        created["manufacturer_id"],
        json!(manufacturer_hidden.to_string())
    );
    assert_eq!(created["profile_id"], json!(profile_visible.to_string()));
    assert_eq!(
        created["module_bay_types"],
        json!([bay_visible.to_string()])
    );
    assert_eq!(created["cooling_method"], json!("liquid"));
    assert_eq!(created["custom_fields"], json!({}));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;

    // The stored echo is the GET payload for a reader who may see it.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{MODULE_TYPES}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, created, "the writer echo equals the stored detail");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{MODULE_TYPES}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the reference grant hides the created type"
    );

    // A row whose Manufacturer, profile and categories are all unreadable can
    // still be updated on an unrelated column: unchanged references are not read.
    let locked_model = format!("p368mcmt-{suffix}-locked");
    let locked_id = seed_module_type(
        &pool,
        &locked_model,
        manufacturer_hidden,
        Some(profile_hidden),
    )
    .await?;
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{locked_id}"),
        Some(json!({"cooling_method": "hybrid"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged unreadable reference is not re-read: {updated}"
    );
    assert_eq!(updated["cooling_method"], json!("hybrid"));
    let stored_profile: Option<Uuid> =
        sqlx::query_scalar("SELECT profile_id FROM dcim_moduletype WHERE id=$1")
            .bind(locked_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_profile,
        Some(profile_hidden),
        "an unrelated-column update cannot move a reference"
    );

    // An outside caller without Update is refused on the same row.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{locked_id}"),
        Some(json!({"cooling_method": "air"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");

    // Changing a reference to one the caller cannot read is refused and stores
    // nothing.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{created_id}"),
        Some(json!({"profile_id": profile_hidden.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_profile: Option<Uuid> =
        sqlx::query_scalar("SELECT profile_id FROM dcim_moduletype WHERE id=$1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_profile,
        Some(profile_visible),
        "the refused reference change stored nothing"
    );

    // A null category list keeps the established validation message.
    let (status, invalid) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{created_id}"),
        Some(json!({"module_bay_types": null})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        invalid["message"]
            .as_str()
            .is_some_and(|message| message.contains("module_bay_types must be an array")),
        "the null category list keeps its message: {invalid}"
    );

    // Delete is its own decision; a refusal leaves the row, a missing row keeps
    // the 404 contract.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{MODULE_TYPES}/{locked_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_moduletype WHERE id=$1")
        .bind(locked_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 1, "a refused delete leaves the row");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MODULE_TYPES}/{locked_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "action-only delete");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_moduletype WHERE id=$1")
        .bind(locked_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the stored row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{MODULE_TYPES}/{locked_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a missing row is a 404");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_bay_type_and_profile_references_and_action_authority() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_bp", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let manufacturer_visible = seed_manufacturer(&pool, &format!("p368mcbp-{suffix}-v")).await?;
    let manufacturer_hidden = seed_manufacturer(&pool, &format!("p368mcbp-{suffix}-h")).await?;
    let owner_visible = seed_owner(&pool, &format!("p368mcbp-{suffix}-v")).await?;
    let owner_hidden = seed_owner(&pool, &format!("p368mcbp-{suffix}-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-mcbp").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 mcbp actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mcbp refs {writer}"),
            &[manufacturer_visible, owner_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-mcbp-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    for (field, body) in [
        (
            "manufacturer_id",
            json!({
                "name": format!("p368mcbp-{suffix}-denied-mfr"),
                "manufacturer_id": manufacturer_hidden.to_string(),
            }),
        ),
        (
            "owner_id",
            json!({
                "name": format!("p368mcbp-{suffix}-denied-owner"),
                "manufacturer_id": manufacturer_visible.to_string(),
                "owner_id": owner_hidden.to_string(),
            }),
        ),
    ] {
        let name = body["name"].as_str().ok_or("name")?.to_string();
        let (status, _) =
            request(&harness.app, &writer_cookie, "POST", BAY_TYPES, Some(body)).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an unreadable {field} refuses the create"
        );
        assert_eq!(
            count_named(&pool, Catalog::BayType, "name", &name).await?,
            0,
            "an unreadable {field} stores nothing"
        );
    }

    let created_name = format!("p368mcbp-{suffix}-created");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        BAY_TYPES,
        Some(json!({
            "name": created_name,
            "manufacturer_id": manufacturer_visible.to_string(),
            "owner_id": owner_visible.to_string(),
            "description": "created",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), Catalog::BayType.item_keys());
    assert_eq!(
        created["manufacturer_id"],
        json!(manufacturer_visible.to_string())
    );
    assert_eq!(created["owner_id"], json!(owner_visible.to_string()));
    assert_eq!(created["description"], json!("created"));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;

    let (status, page) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{BAY_TYPES}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the reference grant reaches the list"
    );
    assert_eq!(
        total(&page),
        0,
        "no bay-type row is inside the reference grant"
    );
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "GET",
        &format!("{BAY_TYPES}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the created bay type is absent from the reference grant"
    );

    // An unrelated-column update needs no Read on the unchanged references.
    let locked_name = format!("p368mcbp-{suffix}-locked");
    let locked_id = seed_bay_type(&pool, &locked_name, Some(manufacturer_hidden)).await?;
    sqlx::query("UPDATE dcim_modulebaytype SET owner_id=$2 WHERE id=$1")
        .bind(locked_id)
        .bind(owner_hidden)
        .execute(&pool)
        .await?;
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{BAY_TYPES}/{locked_id}"),
        Some(json!({"description": "renamed"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "action-only update: {updated}");
    assert_eq!(updated["description"], json!("renamed"));

    // A changed reference the caller cannot read is refused and stores nothing.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{BAY_TYPES}/{created_id}"),
        Some(json!({"owner_id": owner_hidden.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM dcim_modulebaytype WHERE id=$1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_owner,
        Some(owner_visible),
        "the refused reference change stored nothing"
    );

    // Delete: refused for an outsider, 204 for the action-only writer.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{BAY_TYPES}/{locked_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_modulebaytype WHERE id=$1")
        .bind(locked_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 1);
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{BAY_TYPES}/{locked_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_modulebaytype WHERE id=$1")
        .bind(locked_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0);

    // Profiles: the same reference and action contract on `owner_id`.
    let denied_profile = format!("p368mcbp-{suffix}-profile-denied");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PROFILES,
        Some(json!({
            "name": denied_profile,
            "owner_id": owner_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable owner refuses the create"
    );
    assert_eq!(
        count_named(&pool, Catalog::Profile, "name", &denied_profile).await?,
        0
    );

    let profile_name = format!("p368mcbp-{suffix}-profile");
    let (status, profile) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PROFILES,
        Some(json!({
            "name": profile_name,
            "owner_id": owner_visible.to_string(),
            "description": "profile",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized profile: {profile}");
    assert_eq!(response_keys(&profile), Catalog::Profile.item_keys());
    assert_eq!(profile["owner_id"], json!(owner_visible.to_string()));
    let profile_id = Uuid::parse_str(profile["id"].as_str().ok_or("profile id")?)?;

    let locked_profile_name = format!("p368mcbp-{suffix}-profile-locked");
    let locked_profile = seed_profile(&pool, &locked_profile_name, Some(owner_hidden)).await?;
    let (status, patched) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{PROFILES}/{locked_profile}"),
        Some(json!({"description": "renamed"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged unreadable owner is not re-read: {patched}"
    );
    assert_eq!(patched["description"], json!("renamed"));

    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{PROFILES}/{profile_id}"),
        Some(json!({"owner_id": owner_hidden.to_string()})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM dcim_moduletypeprofile WHERE id=$1")
            .bind(profile_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_owner, Some(owner_visible));

    let (status, invalid) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{PROFILES}/{profile_id}"),
        Some(json!({"name": ""})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        invalid["message"]
            .as_str()
            .is_some_and(|message| message.contains("name must contain")),
        "the name rule is unchanged: {invalid}"
    );

    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PATCH",
        &format!("{PROFILES}/{profile_id}"),
        Some(json!({"description": "denied"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{PROFILES}/{profile_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_moduletypeprofile WHERE id=$1")
            .bind(profile_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 1, "a refused delete leaves the profile");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{PROFILES}/{profile_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_moduletypeprofile WHERE id=$1")
            .bind(profile_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_catalog_bulk_partial_success() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_bulk", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let manufacturer_visible = seed_manufacturer(&pool, &format!("p368mcb-{suffix}-v")).await?;
    let manufacturer_hidden = seed_manufacturer(&pool, &format!("p368mcb-{suffix}-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-mcb").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 mcb actions {writer}"),
            &["CREATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mcb refs {writer}"),
            &[manufacturer_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-mcb-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // Module types: one invalid payload, one refused reference, two created.
    let module_prefix = format!("p368mcb-{suffix}-mt");
    let (status, module_bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{MODULE_TYPES}/bulk"),
        Some(json!({
            "items": [
                {"manufacturer_id": manufacturer_visible.to_string(), "model": ""},
                {"manufacturer_id": manufacturer_hidden.to_string(),
                 "model": format!("{module_prefix}-refused")},
                {"manufacturer_id": manufacturer_visible.to_string(),
                 "model": format!("{module_prefix}-1")},
                {"manufacturer_id": manufacturer_visible.to_string(),
                 "model": format!("{module_prefix}-2")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {module_bulk}");
    assert_eq!(
        module_bulk["created"].as_array().map(Vec::len),
        Some(2),
        "the two allowed items persisted"
    );
    assert_eq!(
        module_bulk["errors"].as_array().map(Vec::len),
        Some(2),
        "the refused items are reported"
    );
    let error_indexes: Vec<u64> = module_bulk["errors"]
        .as_array()
        .map(|errors| {
            errors
                .iter()
                .filter_map(|error| error["index"].as_u64())
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        error_indexes,
        vec![1, 2],
        "errors keep the submitted indexes"
    );
    assert_eq!(
        count_named(
            &pool,
            Catalog::ModuleType,
            "model",
            &format!("{module_prefix}-refused")
        )
        .await?,
        0,
        "a refused item leaves no row"
    );
    assert_eq!(
        count_prefix(&pool, Catalog::ModuleType, "model", &module_prefix).await?,
        2,
        "only the two allowed items persisted"
    );

    // Module bay types share the batch/savepoint contract.
    let bay_prefix = format!("p368mcb-{suffix}-bay");
    let (status, bay_bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{BAY_TYPES}/bulk"),
        Some(json!({
            "items": [
                {"name": ""},
                {"name": format!("{bay_prefix}-refused"),
                 "manufacturer_id": manufacturer_hidden.to_string()},
                {"name": format!("{bay_prefix}-1"),
                 "manufacturer_id": manufacturer_visible.to_string()},
                {"name": format!("{bay_prefix}-2"),
                 "manufacturer_id": manufacturer_visible.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bay_bulk}");
    assert_eq!(bay_bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bay_bulk["errors"].as_array().map(Vec::len), Some(2));
    assert_eq!(
        count_named(
            &pool,
            Catalog::BayType,
            "name",
            &format!("{bay_prefix}-refused")
        )
        .await?,
        0,
        "a refused item leaves no row"
    );
    assert_eq!(
        count_prefix(&pool, Catalog::BayType, "name", &bay_prefix).await?,
        2
    );

    // A caller without Create writes nothing and keeps the per-item envelope.
    let no_create_model = format!("p368mcb-{suffix}-no-create");
    let (status, no_create) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{MODULE_TYPES}/bulk"),
        Some(json!({
            "items": [{"manufacturer_id": manufacturer_visible.to_string(), "model": no_create_model}],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the batch keeps its per-item envelope: {no_create}"
    );
    assert_eq!(no_create["created"].as_array().map(Vec::len), Some(0));
    assert_eq!(no_create["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        count_named(&pool, Catalog::ModuleType, "model", &no_create_model).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_catalog_lock_wait_token_scope_denial() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_wait", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let manufacturer = seed_manufacturer(&pool, &format!("p368mcw-{suffix}")).await?;
    let target = seed_module_type(
        &pool,
        &format!("p368mcw-{suffix}-target"),
        manufacturer,
        None,
    )
    .await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-mcw").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 mcw actions {writer}"),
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
            "name": format!("pip368 mcw wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{target}")},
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
        sqlx::query_scalar("SELECT description FROM dcim_moduletype WHERE id = $1")
            .bind(target)
            .fetch_one(&pool)
            .await?;

    // Hold the same graph owner a module-type writer takes first.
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
        .uri(format!("{MODULE_TYPES}/{target}"))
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
        sqlx::query_scalar("SELECT description FROM dcim_moduletype WHERE id = $1")
            .bind(target)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        description_after, description_before,
        "the denied write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_catalog_custom_fields_and_tags_roundtrip() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    create_text_field(&harness, "dcim", "modulebaytype", "pip368_bay").await?;
    create_text_field(&harness, "dcim", "moduletypeprofile", "pip368_profile").await?;
    create_text_field(&harness, "dcim", "moduletype", "pip368_type").await?;

    let manufacturer = seed_manufacturer(&pool, &format!("p368mccf-{suffix}")).await?;
    let owner = seed_owner(&pool, &format!("p368mccf-{suffix}")).await?;
    let tag = seed_tag(&pool, &format!("p368mccf-{suffix}")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-mccf").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 mccf actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 mccf refs {writer}"),
            &[manufacturer, owner, tag],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // A public bay-type body keeps its custom-field and tag documents.
    let bay_name = format!("p368mccf-{suffix}-bay");
    let (status, bay) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        BAY_TYPES,
        Some(json!({
            "name": bay_name,
            "manufacturer_id": manufacturer.to_string(),
            "tags": [tag.to_string()],
            "custom_fields": {"pip368_bay": "kept"},
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "bay type create: {bay}");
    assert_eq!(bay["tags"], json!([tag.to_string()]));
    assert_eq!(bay["custom_fields"]["pip368_bay"], json!("kept"));
    let bay_id = Uuid::parse_str(bay["id"].as_str().ok_or("bay id")?)?;
    let stored_bay: (Value, Vec<String>) =
        sqlx::query_as("SELECT custom_field_data, tags FROM dcim_modulebaytype WHERE id = $1")
            .bind(bay_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_bay.0, json!({"pip368_bay": "kept"}));
    assert_eq!(stored_bay.1, vec![tag.to_string()]);

    // An unknown custom-field key keeps its validation and stores nothing.
    let unknown_name = format!("p368mccf-{suffix}-unknown");
    let (status, invalid) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        BAY_TYPES,
        Some(json!({
            "name": unknown_name,
            "custom_fields": {"pip368_not_defined": "x"},
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown key: {invalid}");
    assert_eq!(
        count_named(&pool, Catalog::BayType, "name", &unknown_name).await?,
        0
    );

    // The same contract on a profile.
    let profile_name = format!("p368mccf-{suffix}-profile");
    let (status, profile) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PROFILES,
        Some(json!({
            "name": profile_name,
            "owner_id": owner.to_string(),
            "tags": [tag.to_string()],
            "custom_fields": {"pip368_profile": "kept"},
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "profile create: {profile}");
    assert_eq!(profile["tags"], json!([tag.to_string()]));
    assert_eq!(profile["custom_fields"]["pip368_profile"], json!("kept"));
    let profile_id = Uuid::parse_str(profile["id"].as_str().ok_or("profile id")?)?;
    let stored_profile: (Value, Vec<String>) =
        sqlx::query_as("SELECT custom_field_data, tags FROM dcim_moduletypeprofile WHERE id = $1")
            .bind(profile_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_profile.0, json!({"pip368_profile": "kept"}));
    assert_eq!(stored_profile.1, vec![tag.to_string()]);

    // The module-type update path keeps the same custom-field validation.
    let module_model = format!("p368mccf-{suffix}-type");
    let module_id = seed_module_type(&pool, &module_model, manufacturer, None).await?;
    let (status, invalid) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{module_id}"),
        Some(json!({"custom_fields": {"pip368_not_defined": "x"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown key: {invalid}");
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_moduletype WHERE id = $1")
            .bind(module_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_document,
        json!({}),
        "the refused write stored nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn module_type_category_delta_reads_only_new_references() -> TestResult {
    let harness = isolated_app::harness("pip368_modcatalog_delta", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let manufacturer = seed_manufacturer(&pool, &format!("p368mcd-{suffix}")).await?;
    // A, B and D stay unreadable to the caller for the whole case; C is the only
    // category grant and the only newly added reference.
    let category_a = seed_bay_type(&pool, &format!("p368mcd-{suffix}-a"), None).await?;
    let category_b = seed_bay_type(&pool, &format!("p368mcd-{suffix}-b"), None).await?;
    let category_c = seed_bay_type(&pool, &format!("p368mcd-{suffix}-c"), None).await?;
    let category_d = seed_bay_type(&pool, &format!("p368mcd-{suffix}-d"), None).await?;

    let mixed_id = seed_module_type(
        &pool,
        &format!("p368mcd-{suffix}-mixed"),
        manufacturer,
        None,
    )
    .await?;
    store_categories(&pool, mixed_id, &[category_a, category_b]).await?;
    let removal_id = seed_module_type(
        &pool,
        &format!("p368mcd-{suffix}-removal"),
        manufacturer,
        None,
    )
    .await?;
    store_categories(&pool, removal_id, &[category_a, category_b]).await?;

    let (caller, caller_name) = seed_restricted_user(&pool, "pip368-mcd").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            caller,
            &format!("pip368 mcd update {caller}"),
            &["UPDATE"],
            &[mixed_id, removal_id],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            caller,
            &format!("pip368 mcd category c {caller}"),
            &[category_c],
        ),
    )
    .await?;
    let caller_cookie = login(&harness.app, &caller_name).await?;

    // Mixed replacement: A is retained (no category Read), B is removed (no
    // category Read) and only the newly added C is read.
    let (status, updated) = request(
        &harness.app,
        &caller_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{mixed_id}"),
        Some(json!({
            "module_bay_types": [category_a.to_string(), category_c.to_string()],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mixed replacement: {updated}");
    let expected = sorted_ids(vec![category_a, category_c]);
    assert_eq!(
        echoed_categories(&updated),
        expected,
        "the echo is the stored category set"
    );
    assert_eq!(
        stored_categories(&pool, mixed_id).await?,
        expected,
        "retained A and new C are the stored edges"
    );
    // The echo came from the write transaction. The category grant is an
    // Inventory `Read` on C's object id, not on this module type: detail stays
    // hidden (404) and the list sees no type row (200/total 0), never a 403.
    let (status, _) = request(
        &harness.app,
        &caller_cookie,
        "GET",
        &format!("{MODULE_TYPES}/{mixed_id}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "no object Read for this type"
    );
    let (status, page) = request(&harness.app, &caller_cookie, "GET", MODULE_TYPES, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&page),
        0,
        "the category grant matches no module type row"
    );

    // A newly added id without a Read grant refuses the whole replacement.
    let (status, _) = request(
        &harness.app,
        &caller_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{mixed_id}"),
        Some(json!({
            "module_bay_types": [
                category_a.to_string(),
                category_c.to_string(),
                category_d.to_string(),
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable newly added category refuses the replacement"
    );
    assert_eq!(
        stored_categories(&pool, mixed_id).await?,
        sorted_ids(vec![category_a, category_c]),
        "a refused replacement writes no edge"
    );

    // Removal-only: no id is added, so no category Read is needed at all.
    let (status, removed) = request(
        &harness.app,
        &caller_cookie,
        "PUT",
        &format!("{MODULE_TYPES}/{removal_id}"),
        Some(json!({"module_bay_types": [category_a.to_string()]})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "removal-only replacement: {removed}"
    );
    assert_eq!(
        echoed_categories(&removed),
        vec![category_a],
        "the echo is the stored category set"
    );
    assert_eq!(
        stored_categories(&pool, removal_id).await?,
        vec![category_a],
        "removing the unreadable B needs no category Read"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
