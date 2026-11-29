//! PIP-368: power panels (`dcim.powerpanel`) are read through the caller's typed
//! Inventory row predicate and written through the transaction-bound mutation
//! port.
//!
//! The class is a registered coarse public type: the closed projection is the
//! `object_type` discriminator plus the row identity. The response exposes no
//! Site or Location name, so a reference needs only its coarse Inventory `Read`
//! and no connection-target ceiling or label masking exists here.
//!
//! Writers take the canonical `MutationAccess` decision on the writer's own
//! transaction: candidate Create plus the newly attached Site and Location
//! Reads, locked Update/Delete, a post-replay stored echo, and one transaction
//! per bulk item. The public payload is a full replacement of the panel columns.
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
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PANELS: &str = "/api/v1/inventory/power-panels";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload: the stored row columns and the structural
/// ids. There is no label and no owner.
const PANEL_KEYS: [&str; 7] = [
    "comments",
    "custom_fields",
    "description",
    "id",
    "location_id",
    "name",
    "site_id",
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

async fn seed_site(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, physical_address, \
          shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_location(pool: &PgPool, site: Uuid, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_location \
         (id, custom_field_data, name, slug, description, lft, rght, tree_id, level, parent_id, \
          site_id, tenant_id, status, facility, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', 0, 0, 0, 0, NULL, $3, NULL, 'active', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(site)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real panel row with a stored custom-field document the public payload can
/// never touch.
async fn seed_panel(
    pool: &PgPool,
    site: Uuid,
    location: Option<Uuid>,
    name: &str,
    document: &Value,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_powerpanel \
         (id, custom_field_data, name, site_id, location_id, description, comments, tags) \
         VALUES ($1, $2::jsonb, $3, $4, $5, '', '', ARRAY[]::text[])",
    )
    .bind(id)
    .bind(document.to_string())
    .bind(name)
    .bind(site)
    .bind(location)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real power feed that blocks the delete of its panel: the only inbound
/// reference to `dcim_powerpanel` in the schema.
async fn seed_referencing_feed(pool: &PgPool, panel: Uuid, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_powerfeed \
         (id, custom_field_data, name, status, type, supply, phase, voltage, amperage, \
          max_utilization, available_power, power_panel_id, rack_id, mark_connected, \
          description, comments, tenant_id, tags) \
         VALUES ($1, '{}'::jsonb, $2, 'active', 'primary', 'ac', 'single-phase', 230, 16, 80, 0, \
                 $3, NULL, false, '', '', NULL, ARRAY[]::text[])",
    )
    .bind(id)
    .bind(name)
    .bind(panel)
    .execute(pool)
    .await?;
    Ok(id)
}

/// One real custom-field definition scoped to the panel content type, created
/// through the production definition service.
async fn create_power_panel_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'powerpanel'",
    )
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
            is_secret,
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

async fn panel_count_named(pool: &PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_powerpanel WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_panel_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_power_panel_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368-pp-read-{suffix}");

    let site_a = seed_site(&pool, &format!("{namespace}-site-a")).await?;
    let site_b = seed_site(&pool, &format!("{namespace}-site-b")).await?;
    let location_a = seed_location(&pool, site_a, &format!("{namespace}-loc-a")).await?;

    let row_a = seed_panel(
        &pool,
        site_a,
        Some(location_a),
        &format!("{namespace}-a"),
        &json!({"pip368": "keep-me"}),
    )
    .await?;
    let row_b = seed_panel(&pool, site_b, None, &format!("{namespace}-b"), &json!({})).await?;
    let row_hidden = seed_panel(
        &pool,
        site_a,
        None,
        &format!("{namespace}-hidden"),
        &json!({}),
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-pp-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 pp read rows {reader}"),
            &[row_a, row_b],
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_name).await?;

    // Scoped page and total.
    let (status, page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&page), 2, "only the granted rows count: {page}");
    let mut ids = item_ids(&page);
    ids.sort();
    let mut expected = vec![row_a.to_string(), row_b.to_string()];
    expected.sort();
    assert_eq!(ids, expected);
    assert!(
        !item_ids(&page)
            .iter()
            .any(|id| id == &row_hidden.to_string()),
        "a row outside the predicate is absent"
    );

    // Search stays inside the visible set and covers only panel columns.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}?limit=100&search={namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched),
        2,
        "a hidden row is not searchable: {searched}"
    );

    // Filters stay inside the same visible set.
    let (status, by_site) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}?limit=100&site_id={site_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_site), 1);
    assert_eq!(item_ids(&by_site), vec![row_a.to_string()]);
    let (status, by_location) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}?limit=100&location_id={location_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_location), 1);
    assert_eq!(item_ids(&by_location), vec![row_a.to_string()]);

    // Ordering and pagination share the visible set and its total.
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}?limit=1&offset=0&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![row_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}?limit=1&offset=1&sort=name&order=asc"),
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
        &format!("{PANELS}?limit=2&offset=2&sort=name&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_page["items"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        total(&empty_page),
        2,
        "the empty-offset fallback keeps the scoped total: {empty_page}"
    );

    // Detail: exact payload shape, the stored columns and structural ids.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut expected_keys = PANEL_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&detail), expected_keys);
    assert_eq!(detail["name"], json!(format!("{namespace}-a")));
    assert_eq!(detail["site_id"], json!(site_a.to_string()));
    assert_eq!(detail["location_id"], json!(location_a.to_string()));
    assert_eq!(detail["description"], json!(""));
    assert_eq!(detail["comments"], json!(""));
    assert_eq!(detail["custom_fields"], json!({}));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{PANELS}/{row_hidden}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row is indistinguishable from a missing one"
    );

    // No applicable read grant is a refusal; a granted-but-empty scope is an
    // empty page, not a 403.
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-pp-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{PANELS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{PANELS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-pp-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 pp empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_list) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{PANELS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&empty_list), 0);
    assert_eq!(item_ids(&empty_list), Vec::<String>::new());
    let (status, _) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{PANELS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows of its active scope.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 pp token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_a}")},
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
        &format!("{PANELS}?limit=100"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let scoped: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(total(&scoped), 1, "the token ceiling selects one row");
    assert_eq!(item_ids(&scoped), vec![row_a.to_string()]);
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "GET",
        &format!("{PANELS}/{row_b}"),
        None,
        None,
        Some(bearer.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a row outside the token scope is hidden"
    );
    assert!(!bytes.is_empty());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn power_panel_writer_authority_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_power_panel_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368-pp-write-{suffix}");

    let site_visible = seed_site(&pool, &format!("{namespace}-site-v")).await?;
    let site_hidden = seed_site(&pool, &format!("{namespace}-site-h")).await?;
    let site_hidden_other = seed_site(&pool, &format!("{namespace}-site-h2")).await?;
    let location_hidden = seed_location(&pool, site_visible, &format!("{namespace}-loc-h")).await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-pp-w").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 pp actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the visible Site is readable; the writer has no panel Read grant, so
    // update and delete prove mutation-only authority.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(writer, &format!("pip368 pp refs {writer}"), &[site_visible]),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-pp-w-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    // The row the writer updates keeps an unreadable Site and Location: only the
    // values it does not change may stay undecided.
    let row_update = seed_panel(
        &pool,
        site_hidden,
        Some(location_hidden),
        &format!("{namespace}-upd"),
        &json!({"pip368": "keep-me"}),
    )
    .await?;
    let row_delete = seed_panel(
        &pool,
        site_visible,
        None,
        &format!("{namespace}-del"),
        &json!({}),
    )
    .await?;
    let row_blocked = seed_panel(
        &pool,
        site_visible,
        None,
        &format!("{namespace}-blocked"),
        &json!({}),
    )
    .await?;
    seed_referencing_feed(&pool, row_blocked, &format!("{namespace}-feed-blocker")).await?;

    // Real custom-field definitions on `dcim.powerpanel`, created through the
    // production definition service. The secret value is routed to the secrets
    // context; the plain value stays in the JSONB column.
    let secret_field = format!("power_panel_secret_{}", unique_suffix());
    let note_field = format!("power_panel_note_{}", unique_suffix());
    create_power_panel_field(&harness, &secret_field, true).await?;
    create_power_panel_field(&harness, &note_field, false).await?;
    let mut set = Map::new();
    set.insert(secret_field.clone(), json!("power-panel-secret-value"));
    set.insert(note_field.clone(), json!("plain-value"));
    let before_write: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_powerpanel WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            "dcim.powerpanel",
            &set,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                existing_values: before_write,
                entity_id: Some(row_update),
                ..Default::default()
            },
        )
        .await?;
    sqlx::query("UPDATE dcim_powerpanel SET custom_field_data = $2 WHERE id = $1")
        .bind(row_update)
        .bind(outcome.custom_field_data.clone())
        .execute(&pool)
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(row_update, outcome.secret_intents)
        .await?;

    // An unreadable Site refuses the create and stores nothing.
    let hidden_site_name = format!("{namespace}-hidden-site");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PANELS,
        Some(json!({
            "name": hidden_site_name,
            "site_id": site_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Site refuses the create"
    );
    assert_eq!(panel_count_named(&pool, &hidden_site_name).await?, 0);

    // An unreadable Location refuses the create and stores nothing.
    let hidden_location_name = format!("{namespace}-hidden-location");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PANELS,
        Some(json!({
            "name": hidden_location_name,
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
    assert_eq!(panel_count_named(&pool, &hidden_location_name).await?, 0);

    // A new reference that does not exist is a validation failure.
    let missing_reference_name = format!("{namespace}-missing-site");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PANELS,
        Some(json!({
            "name": missing_reference_name,
            "site_id": Uuid::now_v7().to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing Site is a validation failure"
    );
    assert_eq!(panel_count_named(&pool, &missing_reference_name).await?, 0);

    // Authorized create: the stored echo and no extra fields.
    let created_name = format!("{namespace}-new");
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        PANELS,
        Some(json!({
            "name": created_name,
            "site_id": site_visible.to_string(),
            "location_id": Value::Null,
            "description": "created",
            "comments": "created-comments",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    let mut expected_keys = PANEL_KEYS.map(str::to_string).to_vec();
    expected_keys.sort();
    assert_eq!(response_keys(&created), expected_keys);
    assert_eq!(created["name"], json!(created_name.as_str()));
    assert_eq!(created["site_id"], json!(site_visible.to_string()));
    assert_eq!(created["location_id"], Value::Null);
    assert_eq!(created["description"], json!("created"));
    assert_eq!(created["comments"], json!("created-comments"));
    assert_eq!(
        created["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null}),
        "masking exposes every applicable definition and no stored secret"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored_document: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_powerpanel WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_document, json!({}));

    // The stored echo is the GET payload.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{PANELS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, created, "the writer echo equals the stored detail");

    // Update needs its own action only. The unchanged Site and Location are not
    // decided again, even though the writer cannot read either one.
    let renamed = format!("{namespace}-renamed");
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{PANELS}/{row_update}"),
        Some(json!({
            "name": renamed,
            "site_id": site_hidden.to_string(),
            "location_id": location_hidden.to_string(),
            "description": "renamed-description",
            "comments": "renamed-comments",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "mutation-only update with unchanged references: {updated}"
    );
    assert_eq!(updated["name"], json!(renamed.as_str()));
    assert_eq!(updated["description"], json!("renamed-description"));
    assert_eq!(updated["comments"], json!("renamed-comments"));
    assert_eq!(
        updated["custom_fields"][&secret_field],
        json!("****"),
        "the mutation echo carries the canonical masked secret"
    );
    assert_eq!(
        updated["custom_fields"][&note_field],
        json!("plain-value"),
        "the mutation echo carries the stored plain value"
    );
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{PANELS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, updated, "the update echo equals the stored detail");
    let (stored_document, bindings): (Value, i64) = sqlx::query_as(
        "SELECT p.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = p.id AND b.field_key = $3) \
         FROM dcim_powerpanel p WHERE p.id = $1",
    )
    .bind(row_update)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_document["pip368"],
        json!("keep-me"),
        "an update never rewrites an unknown stored key"
    );
    assert_eq!(
        stored_document[&note_field],
        json!("plain-value"),
        "the plain value stays in the stored document"
    );
    assert!(
        stored_document.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert_eq!(bindings, 1, "the secret binding survives the update");

    // The list path uses the same masking owner: a real page item exposes the
    // masked secret and the plain value, never the raw document.
    let (status, cf_page) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{PANELS}?limit=100&search={renamed}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let cf_item = cf_page["items"]
        .as_array()
        .ok_or("custom-field page items")?
        .iter()
        .find(|item| item["id"] == json!(row_update.to_string()))
        .ok_or("custom-field panel in page")?;
    assert_eq!(cf_item["custom_fields"][&secret_field], json!("****"));
    assert_eq!(cf_item["custom_fields"][&note_field], json!("plain-value"));

    // Moving the panel to an unreadable Site is refused and keeps the stored row.
    let (status, denial) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{PANELS}/{row_update}"),
        Some(json!({
            "name": format!("{namespace}-must-not-persist"),
            "site_id": site_hidden_other.to_string(),
            "location_id": location_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a moved reference needs its own Read: {denial}"
    );
    let stored_row: (String, Uuid) =
        sqlx::query_as("SELECT name, site_id FROM dcim_powerpanel WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored_row,
        (renamed.clone(), site_hidden),
        "the refused update stored nothing"
    );

    // A missing row keeps the 404 contract.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PUT",
        &format!("{PANELS}/{}", Uuid::now_v7()),
        Some(json!({
            "name": "missing",
            "site_id": site_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete is its own decision; a missing row is 404 for this family.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{PANELS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM dcim_powerpanel WHERE id = $1")
        .bind(row_delete)
        .fetch_one(&pool)
        .await?;
    assert_eq!(remaining, 0, "the stored row is removed");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{PANELS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "a missing row stays 404");

    // A real referencing power feed blocks the delete through the shared guard.
    let (status, blocked) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{PANELS}/{row_blocked}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::CONFLICT, "referenced panel: {blocked}");
    assert_eq!(blocked["code"], json!("DELETE_BLOCKED"));
    let blocked_still_there: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_powerpanel WHERE id = $1")
            .bind(row_blocked)
            .fetch_one(&pool)
            .await?;
    assert_eq!(blocked_still_there, 1, "the blocked delete removed nothing");

    // Denied writes leave no trace.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{PANELS}/{row_update}"),
        Some(json!({
            "name": format!("{namespace}-outsider"),
            "site_id": site_hidden.to_string(),
            "location_id": location_hidden.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Update grant is refused");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{PANELS}/{row_update}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        PANELS,
        Some(json!({
            "name": format!("{namespace}-outsider-create"),
            "site_id": site_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(
        panel_count_named(&pool, &format!("{namespace}-outsider-create")).await?,
        0
    );

    // Bulk create keeps the per-item contract: one refused reference and one real
    // constraint failure fail alone while the allowed items commit.
    let bulk_prefix = format!("pip368-bulk-pp-{suffix}");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_too_long = format!("{bulk_prefix}-{}", "x".repeat(101));
    let bulk_denied = format!("{bulk_prefix}-denied");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{PANELS}/bulk"),
        Some(json!({
            "items": [
                {"name": bulk_ok_1, "site_id": site_visible.to_string()},
                {"name": bulk_too_long, "site_id": site_visible.to_string()},
                {"name": bulk_denied, "site_id": site_hidden.to_string()},
                {"name": bulk_ok_2, "site_id": site_visible.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    for item in bulk["created"].as_array().ok_or("bulk created items")? {
        assert_eq!(
            item["custom_fields"],
            json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null}),
            "the bulk page uses the same masked owner and exposes no secret"
        );
    }
    assert_eq!(panel_count_named(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(
        panel_count_named(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        panel_count_named(&pool, &bulk_too_long).await?,
        0,
        "a constraint failure leaves no partial row"
    );

    // A caller without Create writes no row; the envelope stays per-item.
    let no_create_item = format!("{namespace}-no-create");
    let (status, no_create_bulk) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        &format!("{PANELS}/bulk"),
        Some(json!({
            "items": [
                {"name": no_create_item, "site_id": site_visible.to_string()},
            ],
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the family keeps its per-item envelope: {no_create_bulk}"
    );
    assert_eq!(no_create_bulk["created"].as_array().map(Vec::len), Some(0));
    assert_eq!(no_create_bulk["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        panel_count_named(&pool, &no_create_item).await?,
        0,
        "a no-Create bulk caller writes no row"
    );

    // An active personal token narrowed while it really waits on the owning graph
    // lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 pp wait token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row_update}")},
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
    let name_before: String = sqlx::query_scalar("SELECT name FROM dcim_powerpanel WHERE id = $1")
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    // The update payload is a full replacement: a description-only body is rejected
    // by deserialization before the repository and would never queue on the graph
    // lock. Repeat the stored values and change only the description.
    let pending_body = json!({
        "name": renamed,
        "site_id": site_hidden.to_string(),
        "location_id": location_hidden.to_string(),
        "description": format!("must-not-persist-{suffix}"),
        "comments": "renamed-comments",
    })
    .to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{PANELS}/{row_update}"))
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
    let stored_description: String =
        sqlx::query_scalar("SELECT description FROM dcim_powerpanel WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert!(
        !stored_description.starts_with("must-not-persist"),
        "the denied write stored nothing"
    );
    let name_after: String = sqlx::query_scalar("SELECT name FROM dcim_powerpanel WHERE id = $1")
        .bind(row_update)
        .fetch_one(&pool)
        .await?;
    assert_eq!(name_after, name_before, "the denied write stored nothing");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
