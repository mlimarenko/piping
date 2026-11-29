//! PIP-368: rack reservations (`dcim.rackreservation`) are read through the
//! caller's typed Inventory row predicate and written through the
//! transaction-bound mutation port.
//!
//! `dcim.rackreservation` is a registered coarse public type: the closed
//! projection is the `object_type` discriminator plus the row identity. The
//! response exposes the reserved Rack and Tenant ids only, so those references
//! need their coarse Inventory `Read` and no connection-target ceiling.
//!
//! `user_id` is a ground special reference: no `users.user` content type exists,
//! so the writer locks the `identity_user` row `FOR SHARE` without compiling a
//! read predicate, and `user_name` is rendered from that stored row. The list
//! joins the identity row from the left, so an orphan `user_id` still yields the
//! reservation with a NULL `user_name`.
//!
//! No table holds a foreign key onto `dcim_rackreservation`, so a delete-guard
//! blocker cannot be produced from a real referencing row and no such case is
//! asserted here.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::secrets::application::INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE;
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RESERVATIONS: &str = "/api/v1/inventory/rack-reservations";
const POLICIES: &str = "/api/v1/admin/access-control/policies";

/// The exact single-object payload of the family: the stored columns and the two
/// resolved identity references. There is no owner label and no relation field.
const RESERVATION_KEYS: [&str; 10] = [
    "comments",
    "custom_fields",
    "description",
    "id",
    "rack_id",
    "status",
    "tenant_id",
    "units",
    "user_id",
    "user_name",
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

fn expected_keys() -> Vec<String> {
    let mut keys = RESERVATION_KEYS.map(str::to_string).to_vec();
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

fn item_by_id<'a>(body: &'a Value, id: Uuid) -> Option<&'a Value> {
    body["items"]
        .as_array()?
        .iter()
        .find(|item| item["id"] == json!(id.to_string()))
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

async fn seed_site(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-site-{}", unique_suffix());
    // `dcim_site` carries the inventory capture trigger: fixture seeding declares
    // the native origin on its own transaction, as the shared seeders do.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO dcim_site \
         (id, custom_field_data, name, slug, status, facility, description, physical_address, \
          shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_rack(pool: &PgPool, prefix: &str, site: Uuid) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-rack-{}", unique_suffix());
    // `dcim_rack` carries the inventory capture trigger.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO dcim_rack (id, custom_field_data, name, status, serial, width, u_height, \
         desc_units, comments, site_id, description, starting_unit) \
         VALUES ($1, '{}'::jsonb, $2, 'active', '', 19, 42, false, '', $3, '', 1)",
    )
    .bind(id)
    .bind(&name)
    .bind(site)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

async fn seed_tenant(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tenant-{}", unique_suffix());
    // `tenancy_tenant` carries the inventory capture trigger.
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
async fn seed_reservation(
    pool: &PgPool,
    rack_id: Uuid,
    user_id: Uuid,
    status: &str,
    units: &[i16],
    description: &str,
    comments: &str,
    tenant_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_rackreservation \
         (id, custom_field_data, units, rack_id, user_id, status, tenant_id, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(units.to_vec())
    .bind(rack_id)
    .bind(user_id)
    .bind(status)
    .bind(tenant_id)
    .bind(description)
    .bind(comments)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn reservation_count_described(pool: &PgPool, description: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_rackreservation WHERE description = $1")
            .bind(description)
            .fetch_one(pool)
            .await?,
    )
}

async fn reservation_count_prefix(pool: &PgPool, prefix: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM dcim_rackreservation WHERE description LIKE $1")
            .bind(format!("{prefix}%"))
            .fetch_one(pool)
            .await?,
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_reservation_read_scope_and_token_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip368_rres_r", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368rres-{suffix}");

    let site = seed_site(&pool, &namespace).await?;
    let rack_a = seed_rack(&pool, &namespace, site).await?;
    let rack_b = seed_rack(&pool, &namespace, site).await?;
    let tenant = seed_tenant(&pool, &namespace).await?;

    let (user_a, user_a_name) = seed_restricted_user(&pool, "pip368-rres-a").await?;
    let (user_b, user_b_name) = seed_restricted_user(&pool, "pip368-rres-b").await?;

    // `units` is stored as an array: the returned value must keep its order.
    let row_a = seed_reservation(
        &pool,
        rack_a,
        user_a,
        "active",
        &[3, 1, 2],
        &format!("{namespace}-a"),
        &format!("{namespace}-a-comment"),
        Some(tenant),
    )
    .await?;
    let row_b = seed_reservation(
        &pool,
        rack_b,
        user_b,
        "planned",
        &[10],
        &format!("{namespace}-b"),
        "",
        None,
    )
    .await?;
    // The hidden row sorts first and shares rack and user with `row_a`, so a
    // missing row predicate would show up in the page, the total and the filters.
    let row_hidden = seed_reservation(
        &pool,
        rack_a,
        user_a,
        "active",
        &[7],
        &format!("{namespace}-0-hidden"),
        "",
        None,
    )
    .await?;

    let (reader, reader_name) = seed_restricted_user(&pool, "pip368-rres-reader").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            reader,
            &format!("pip368 rres rows {reader}"),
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
        &format!("{RESERVATIONS}?limit=100"),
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
    assert_eq!(
        item_by_id(&page, row_a).ok_or("row_a present")?["user_name"],
        json!(user_a_name),
        "the page renders the referenced identity label"
    );
    assert_eq!(
        item_by_id(&page, row_b).ok_or("row_b present")?["user_name"],
        json!(user_b_name)
    );

    // Search stays inside the visible set and covers units, status, description
    // and comments.
    let (status, searched) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&search={namespace}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        total(&searched),
        2,
        "a hidden row is not searchable: {searched}"
    );
    let (status, by_comment) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&search={namespace}-a-comment"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_comment), 1);
    assert_eq!(item_ids(&by_comment), vec![row_a.to_string()]);

    // Filters stay inside the same visible set.
    let (status, by_rack) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&rack_id={rack_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_rack), 1);
    assert_eq!(item_ids(&by_rack), vec![row_a.to_string()]);
    let (status, by_user) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&user_id={user_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_user), 1);
    assert_eq!(item_ids(&by_user), vec![row_a.to_string()]);
    let (status, by_status) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&status=planned"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_status), 1);
    assert_eq!(item_ids(&by_status), vec![row_b.to_string()]);
    let (status, by_tenant) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&tenant_id={tenant}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&by_tenant), 1);
    assert_eq!(item_ids(&by_tenant), vec![row_a.to_string()]);

    // Ordering and pagination share the visible set and its total.
    let (status, first_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=1&offset=0&sort=description&order=asc"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&first_page), vec![row_a.to_string()]);
    let (status, second_page) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=1&offset=1&sort=description&order=asc"),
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
        &format!("{RESERVATIONS}?limit=1&offset=2&sort=description&order=asc"),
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

    // Detail: exact payload shape, the stored columns and the resolved label.
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response_keys(&detail), expected_keys());
    assert_eq!(detail["rack_id"], json!(rack_a.to_string()));
    assert_eq!(detail["user_id"], json!(user_a.to_string()));
    assert_eq!(detail["user_name"], json!(user_a_name));
    assert_eq!(detail["status"], json!("active"));
    assert_eq!(detail["tenant_id"], json!(tenant.to_string()));
    assert_eq!(detail["units"], json!([3, 1, 2]), "units keep array order");
    assert_eq!(detail["description"], json!(format!("{namespace}-a")));
    assert_eq!(detail["comments"], json!(format!("{namespace}-a-comment")));
    assert_eq!(detail["custom_fields"], json!({}));
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RESERVATIONS}/{row_hidden}"),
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
    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-rres-out").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Inventory read grant");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "GET",
        &format!("{RESERVATIONS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (empty, empty_name) = seed_restricted_user(&pool, "pip368-rres-empty").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            empty,
            &format!("pip368 rres empty {empty}"),
            &[Uuid::now_v7()],
        ),
    )
    .await?;
    let empty_cookie = login(&harness.app, &empty_name).await?;
    let (status, empty_page) = request(
        &harness.app,
        &empty_cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=10"),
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
        &format!("{RESERVATIONS}/{row_a}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A personal token narrows the rows of its active scopes.
    let (status, token_body) = request(
        &harness.app,
        &reader_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 rres token {suffix}"),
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
        &format!("{RESERVATIONS}?limit=100"),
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
        &format!("{RESERVATIONS}/{row_b}"),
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
async fn rack_reservation_writer_authority_echo_and_bulk() -> TestResult {
    let harness = isolated_app::harness("pip368_rres_w", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368rresw-{suffix}");

    let site = seed_site(&pool, &namespace).await?;
    let rack_visible = seed_rack(&pool, &namespace, site).await?;
    let rack_hidden = seed_rack(&pool, &namespace, site).await?;
    let tenant_visible = seed_tenant(&pool, &namespace).await?;

    // The referenced admin identity of a reservation. It is not an Inventory
    // content type, so the writer needs no Inventory grant for it.
    let (reserved_user, reserved_user_name) =
        seed_restricted_user(&pool, "pip368-rres-target").await?;
    let (other_user, other_user_name) = seed_restricted_user(&pool, "pip368-rres-other").await?;

    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-rres-writer").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 rres actions {writer}"),
            &["CREATE", "UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    // Only the visible Rack and Tenant are readable. The writer has no reservation
    // Read grant, so update and delete prove mutation-only authority.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 rres refs {writer}"),
            &[rack_visible, tenant_visible],
        ),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_name).await?;

    // A mutation-only writer with no Inventory Read grant at all: a full-payload
    // update that keeps its references must pass without a second reference Read.
    let (updater, updater_name) = seed_restricted_user(&pool, "pip368-rres-updater").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            updater,
            &format!("pip368 rres updater {updater}"),
            &["UPDATE", "DELETE"],
            &[],
        ),
    )
    .await?;
    let updater_cookie = login(&harness.app, &updater_name).await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-rres-outsider").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    let row_update = seed_reservation(
        &pool,
        rack_visible,
        reserved_user,
        "active",
        &[1, 2],
        &format!("{namespace}-update"),
        "",
        None,
    )
    .await?;
    let row_delete = seed_reservation(
        &pool,
        rack_visible,
        reserved_user,
        "active",
        &[9],
        &format!("{namespace}-delete"),
        "",
        None,
    )
    .await?;

    // A caller without Create writes no row.
    let denied_description = format!("{namespace}-denied-create");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        RESERVATIONS,
        Some(json!({
            "units": [1],
            "rack_id": rack_visible.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "reserved",
            "description": denied_description,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create grant is refused");
    assert_eq!(
        reservation_count_described(&pool, &denied_description).await?,
        0
    );

    // An unreadable new Rack reference refuses the create and stores nothing.
    let hidden_rack_description = format!("{namespace}-hidden-rack");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        RESERVATIONS,
        Some(json!({
            "units": [1],
            "rack_id": rack_hidden.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "reserved",
            "description": hidden_rack_description,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable Rack refuses the create"
    );
    assert_eq!(
        reservation_count_described(&pool, &hidden_rack_description).await?,
        0
    );

    // A missing admin identity is a validation error, not a stored row.
    let missing_user_description = format!("{namespace}-missing-user");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        RESERVATIONS,
        Some(json!({
            "units": [1],
            "rack_id": rack_visible.to_string(),
            "user_id": Uuid::now_v7().to_string(),
            "status": "reserved",
            "description": missing_user_description,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "user_id does not exist is a validation error"
    );
    assert_eq!(
        reservation_count_described(&pool, &missing_user_description).await?,
        0
    );

    // Authorized create: the stored echo, including the resolved identity label
    // and the array order of `units`. The omitted description and comment keep
    // their empty defaults.
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        RESERVATIONS,
        Some(json!({
            "units": [5, 3, 1],
            "rack_id": rack_visible.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "reserved",
            "tenant_id": tenant_visible.to_string(),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), expected_keys());
    assert_eq!(created["rack_id"], json!(rack_visible.to_string()));
    assert_eq!(created["user_id"], json!(reserved_user.to_string()));
    assert_eq!(created["user_name"], json!(reserved_user_name));
    assert_eq!(created["status"], json!("reserved"));
    assert_eq!(created["tenant_id"], json!(tenant_visible.to_string()));
    assert_eq!(created["units"], json!([5, 3, 1]));
    assert_eq!(
        created["description"],
        json!(""),
        "an omitted description is empty"
    );
    assert_eq!(
        created["comments"],
        json!(""),
        "an omitted comment is empty"
    );
    assert_eq!(created["custom_fields"], json!({}));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let created_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_rackreservation WHERE id = $1")
            .bind(created_id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(created_rows, 1);

    // The stored echo is the detail payload produced by the writer itself, not a
    // pool read after commit.
    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RESERVATIONS}/{created_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail, created, "the writer echo equals the stored detail");

    // Update with unchanged references needs its own action only: this caller has
    // no Inventory Read grant, so no second reference Read can have happened. The
    // preimage has no Tenant, and the payload adds none, so no Tenant decision is
    // taken either.
    let updated_description = format!("{namespace}-updated");
    let (status, updated) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row_update}"),
        Some(json!({
            "units": [4, 2],
            "rack_id": rack_visible.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "planned",
            "description": updated_description,
            "comments": "updated",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["rack_id"], json!(rack_visible.to_string()));
    assert_eq!(updated["user_id"], json!(reserved_user.to_string()));
    assert_eq!(updated["user_name"], json!(reserved_user_name));
    assert_eq!(updated["status"], json!("planned"));
    assert_eq!(updated["tenant_id"], Value::Null);
    assert_eq!(updated["units"], json!([4, 2]));
    assert_eq!(updated["description"], json!(updated_description));
    assert_eq!(updated["comments"], json!("updated"));

    // A changed Rack reference is decided again: the updater cannot read this
    // Rack, so the payload is refused and the stored row keeps its Rack.
    let (status, _) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row_update}"),
        Some(json!({
            "units": [4],
            "rack_id": rack_hidden.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "planned",
            "description": format!("{namespace}-must-not-persist"),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable new Rack reference is refused"
    );
    let stored_rack: Uuid =
        sqlx::query_scalar("SELECT rack_id FROM dcim_rackreservation WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_rack, rack_visible);

    // A changed admin identity is validated and locked; a missing one is refused.
    let (status, _) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row_update}"),
        Some(json!({
            "units": [4],
            "rack_id": rack_visible.to_string(),
            "user_id": Uuid::now_v7().to_string(),
            "status": "planned",
            "description": format!("{namespace}-missing-user-update"),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let stored_user: Uuid =
        sqlx::query_scalar("SELECT user_id FROM dcim_rackreservation WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_user, reserved_user);

    // A changed, readable admin identity renders the new label.
    let (status, renamed) = request(
        &harness.app,
        &updater_cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row_update}"),
        Some(json!({
            "units": [4],
            "rack_id": rack_visible.to_string(),
            "user_id": other_user.to_string(),
            "status": "planned",
            "description": updated_description,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(renamed["user_id"], json!(other_user.to_string()));
    assert_eq!(renamed["user_name"], json!(other_user_name));

    // Denied update and delete write nothing.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row_update}"),
        Some(json!({
            "units": [1],
            "rack_id": rack_visible.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "active",
            "description": format!("{namespace}-denied-update"),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let stored_description: String =
        sqlx::query_scalar("SELECT description FROM dcim_rackreservation WHERE id = $1")
            .bind(row_update)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored_description, updated_description);
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{RESERVATIONS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete grant is refused");
    assert_eq!(
        reservation_count_described(&pool, &format!("{namespace}-delete")).await?,
        1
    );

    // An active personal token narrowed while it really waits on the owning graph
    // lock: the current decision refuses and nothing is stored.
    let (status, token_body) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 rres wait token {suffix}"),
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
    let pending_description = format!("{namespace}-must-not-persist");
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let pending_body = json!({
        "units": [4],
        "rack_id": rack_visible.to_string(),
        "user_id": other_user.to_string(),
        "status": "planned",
        "description": pending_description,
    })
    .to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{RESERVATIONS}/{row_update}"))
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
    assert_eq!(
        reservation_count_described(&pool, &pending_description).await?,
        0,
        "the denied write stored nothing"
    );

    // Delete is its own decision; this family keeps the 404 for a missing row.
    let (status, _) = request(
        &harness.app,
        &updater_cookie,
        "DELETE",
        &format!("{RESERVATIONS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "authorized delete");
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_rackreservation WHERE id = $1")
            .bind(row_delete)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "the stored row is removed");
    let (status, _) = request(
        &harness.app,
        &updater_cookie,
        "DELETE",
        &format!("{RESERVATIONS}/{row_delete}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a missing row keeps the 404 contract"
    );

    // Bulk create keeps the per-item partial-success contract: every item is its
    // own transaction, so a refused item leaves no row while the allowed items
    // commit with their stored echo.
    let bulk_prefix = format!("{namespace}-bulk");
    let bulk_ok_1 = format!("{bulk_prefix}-1");
    let bulk_denied = format!("{bulk_prefix}-denied");
    let bulk_missing_user = format!("{bulk_prefix}-missing-user");
    let bulk_ok_2 = format!("{bulk_prefix}-2");
    let (status, bulk) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        &format!("{RESERVATIONS}/bulk"),
        Some(json!({
            "items": [
                {"units": [8, 6], "rack_id": rack_visible.to_string(),
                 "user_id": reserved_user.to_string(), "status": "reserved",
                 "description": bulk_ok_1},
                {"units": [1], "rack_id": rack_hidden.to_string(),
                 "user_id": reserved_user.to_string(), "status": "reserved",
                 "description": bulk_denied},
                {"units": [1], "rack_id": rack_visible.to_string(),
                 "user_id": Uuid::now_v7().to_string(), "status": "reserved",
                 "description": bulk_missing_user},
                {"units": [7], "rack_id": rack_visible.to_string(),
                 "user_id": reserved_user.to_string(), "status": "planned",
                 "description": bulk_ok_2},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "bulk result: {bulk}");
    assert_eq!(bulk["created"].as_array().map(Vec::len), Some(2));
    assert_eq!(bulk["errors"].as_array().map(Vec::len), Some(2));
    let created_units: Vec<Value> = bulk["created"]
        .as_array()
        .ok_or("created items")?
        .iter()
        .map(|item| item["units"].clone())
        .collect();
    assert!(
        created_units.contains(&json!([8, 6])),
        "array order survives"
    );
    assert!(created_units.contains(&json!([7])));
    assert_eq!(
        bulk["created"]
            .as_array()
            .ok_or("created items")?
            .iter()
            .map(|item| item["user_name"].clone())
            .collect::<Vec<Value>>(),
        vec![json!(reserved_user_name), json!(reserved_user_name)]
    );
    assert_eq!(reservation_count_described(&pool, &bulk_ok_1).await?, 1);
    assert_eq!(reservation_count_described(&pool, &bulk_ok_2).await?, 1);
    assert_eq!(
        reservation_count_described(&pool, &bulk_denied).await?,
        0,
        "a refused item leaves no partial row"
    );
    assert_eq!(
        reservation_count_described(&pool, &bulk_missing_user).await?,
        0,
        "a validation failure leaves no partial row"
    );
    assert_eq!(
        reservation_count_prefix(&pool, &bulk_prefix).await?,
        2,
        "only the two allowed items persisted"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A changed reference is decided before the UPDATE. This case holds the request
/// on a later, real wait (the changed identity-user row lock), narrows the
/// token's Read scope meanwhile, keeps Update, and proves the post-mutation
/// reference replay refuses with the canonical scope denial and stores nothing.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_reservation_changed_reference_revoke_while_waiting() -> TestResult {
    let harness = isolated_app::harness("pip368_rres_late", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368rreslate-{suffix}");

    let site = seed_site(&pool, &namespace).await?;
    let rack_old = seed_rack(&pool, &namespace, site).await?;
    let rack_new = seed_rack(&pool, &namespace, site).await?;
    let (user_old, _) = seed_restricted_user(&pool, "pip368-rres-late-old").await?;
    let (user_new, _) = seed_restricted_user(&pool, "pip368-rres-late-new").await?;
    let row = seed_reservation(
        &pool,
        rack_old,
        user_old,
        "active",
        &[2],
        &format!("{namespace}-row"),
        "",
        None,
    )
    .await?;

    // The caller keeps Update throughout. The reference it moves to is readable
    // only through the token's Read scope, which is narrowed during the wait.
    let (writer, writer_name) = seed_restricted_user(&pool, "pip368-rres-late-writer").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &action_policy(
            writer,
            &format!("pip368 rres late update {writer}"),
            &["UPDATE"],
            &[],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_read(
            writer,
            &format!("pip368 rres late ref {writer}"),
            &[rack_new],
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
            "name": format!("pip368 rres late token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{row}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{rack_new}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "late-wait token created");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;

    // Hold the changed identity-user row the writer must lock, after its changed
    // Rack Read has already been accepted.
    let mut holder = pool.begin().await?;
    sqlx::query("SELECT id FROM identity_user WHERE id = $1 FOR UPDATE")
        .bind(user_new)
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let pending_body = json!({
        "units": [2],
        "rack_id": rack_new.to_string(),
        "user_id": user_new.to_string(),
        "status": "active",
        "description": format!("{namespace}-must-not-persist"),
    })
    .to_string();
    let pending = axum::http::Request::builder()
        .method("PUT")
        .uri(format!("{RESERVATIONS}/{row}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(axum::body::Body::from(pending_body))
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let app: Router = harness.app.clone();
    let waiting = tokio::spawn(async move { app.oneshot(pending).await });

    // The writer is really waiting on the user row lock and already holds the
    // identity_user relation lock; a transactionid wait carries no relation id, so
    // the blocked pid is identified through its granted relation lock.
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let waiting_now: bool = sqlx::query_scalar(
                "SELECT EXISTS ( \
                   SELECT 1 FROM pg_locks w \
                   JOIN pg_locks g ON g.pid = w.pid AND g.granted \
                     AND g.relation = 'identity_user'::regclass \
                   WHERE w.locktype = 'transactionid' AND NOT w.granted \
                     AND $1 = ANY(pg_blocking_pids(w.pid)))",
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
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'READ'",
    )
    .bind(token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(narrowed, 1, "the Read scope is removed while it waits");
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
        "the changed-reference Read lost its scope: {denial}"
    );
    assert_eq!(denial["code"], json!("TOKEN_SCOPE_DENIED"));

    let stored: (Uuid, Uuid, String) = sqlx::query_as(
        "SELECT rack_id, user_id, description FROM dcim_rackreservation WHERE id = $1",
    )
    .bind(row)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored,
        (rack_old, user_old, format!("{namespace}-row")),
        "the denied write kept the stored attachment and description"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A real custom-field definition scoped to the rack-reservation content type,
/// so the masking decision is the owner's registry decision, not a test flag.
/// The definition is fixture input, not the subject of this case: it is seeded
/// with the native provenance every inventory-capture trigger requires.
async fn create_rack_reservation_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type \
         WHERE app_label = 'dcim' AND model = 'rackreservation'",
    )
    .fetch_one(&pool)
    .await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    let definition = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO custom_field (id,name,label,field_type,is_secret) \
         VALUES ($1,$2,$2,'text',$3)",
    )
    .bind(definition)
    .bind(field)
    .bind(is_secret)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type (custom_field_id, content_type_id) VALUES ($1,$2)",
    )
    .bind(definition)
    .bind(content_type_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Rack-reservation responses use the canonical custom-field masking owner: a
/// real classified secret is masked on list, detail, both writer echoes and
/// bulk, a plain value is exposed, an unknown stored key is not, and the stored
/// document/binding survive. The public reservation payload has no custom-field
/// member, so a request cannot overwrite the binding through it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rack_reservation_classified_secret_is_masked() -> TestResult {
    let harness = isolated_app::harness("pip368_rres_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let namespace = format!("pip368rrescf-{suffix}");
    let site = seed_site(&pool, &namespace).await?;
    let rack = seed_rack(&pool, &namespace, site).await?;
    let (reserved_user, _) = seed_restricted_user(&pool, "pip368-rres-cf-user").await?;
    let description = format!("{namespace}-row");
    let document = json!({"pip368": "keep-me"});
    let row = seed_reservation(
        &pool,
        rack,
        reserved_user,
        "active",
        &[1],
        &description,
        "",
        None,
    )
    .await?;
    let mut document_tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *document_tx)
        .await?;
    sqlx::query("UPDATE dcim_rackreservation SET custom_field_data = $2 WHERE id = $1")
        .bind(row)
        .bind(document.clone())
        .execute(&mut *document_tx)
        .await?;
    document_tx.commit().await?;

    let secret_field = format!("rack_reservation_secret_{}", unique_suffix());
    let note_field = format!("rack_reservation_note_{}", unique_suffix());
    create_rack_reservation_field(&harness, &secret_field, true).await?;
    create_rack_reservation_field(&harness, &note_field, false).await?;
    let mut set = Map::new();
    set.insert(secret_field.clone(), json!("rack-reservation-secret-value"));
    set.insert(note_field.clone(), json!("plain-value"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token(
            "dcim.rackreservation",
            &set,
            piping_inventory_domain::custom_fields::application::CustomFieldWriteContext {
                existing_values: document.clone(),
                entity_id: Some(row),
                ..Default::default()
            },
        )
        .await?;
    let mut document_tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *document_tx)
        .await?;
    sqlx::query("UPDATE dcim_rackreservation SET custom_field_data = $2 WHERE id = $1")
        .bind(row)
        .bind(outcome.custom_field_data.clone())
        .execute(&mut *document_tx)
        .await?;
    document_tx.commit().await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(row, outcome.secret_intents)
        .await?;

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RESERVATIONS}/{row}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "reservation detail: {detail}");
    assert_eq!(response_keys(&detail), expected_keys());
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "the detail uses the canonical masked secret"
    );
    assert_eq!(detail["custom_fields"][&note_field], json!("plain-value"));
    assert!(
        detail["custom_fields"].get("pip368").is_none(),
        "a stored key with no definition is not exposed"
    );

    let (status, page) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RESERVATIONS}?limit=100&search={description}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "reservation page: {page}");
    let page_item = page["items"]
        .as_array()
        .ok_or("reservation custom-field page")?
        .iter()
        .find(|item| item["id"] == json!(row.to_string()))
        .ok_or("reservation custom-field row in page")?;
    assert_eq!(page_item["custom_fields"][&secret_field], json!("****"));
    assert_eq!(
        page_item["custom_fields"][&note_field],
        json!("plain-value")
    );

    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row}"),
        Some(json!({
            "units": [2],
            "rack_id": rack.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "active",
            "description": format!("{namespace}-updated"),
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "reservation update echo: {updated}");
    assert_eq!(updated["custom_fields"][&secret_field], json!("****"));
    assert_eq!(updated["custom_fields"][&note_field], json!("plain-value"));

    let created_description = format!("{namespace}-created");
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        RESERVATIONS,
        Some(json!({
            "units": [3],
            "rack_id": rack.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "active",
            "description": created_description,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "reservation create echo: {created}"
    );
    assert_eq!(
        created["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null}),
        "a new reservation exposes both definitions unset, never a stored secret"
    );

    let bulk_description = format!("{namespace}-bulk");
    let (status, bulk) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{RESERVATIONS}/bulk"),
        Some(json!({"items": [{
            "units": [4],
            "rack_id": rack.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "active",
            "description": bulk_description,
        }]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "reservation bulk echo: {bulk}");
    let bulk_item = bulk["created"]
        .as_array()
        .and_then(|items| items.first())
        .ok_or("bulk reservation echo")?;
    assert_eq!(
        bulk_item["custom_fields"],
        json!({(secret_field.clone()): Value::Null, (note_field.clone()): Value::Null})
    );

    // The public payload has no custom-field member: an injected one is ignored,
    // so the stored binding is not rewritten by a writer who never read it.
    let (status, _ignored) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{RESERVATIONS}/{row}"),
        Some(json!({
            "units": [2],
            "rack_id": rack.to_string(),
            "user_id": reserved_user.to_string(),
            "status": "active",
            "description": format!("{namespace}-updated"),
            "custom_fields": {secret_field.clone(): "attacker-value"},
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the unknown member is ignored");

    let (stored, bindings): (Value, i64) = sqlx::query_as(
        "SELECT rr.custom_field_data, \
                (SELECT count(*) FROM secret_usage_binding b \
                 WHERE b.consumer_type = $2 AND b.consumer_id = rr.id AND b.field_key = $3) \
         FROM dcim_rackreservation rr WHERE rr.id = $1",
    )
    .bind(row)
    .bind(INVENTORY_CUSTOM_FIELD_CONSUMER_TYPE)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored["pip368"], json!("keep-me"));
    assert_eq!(stored[&note_field], json!("plain-value"));
    assert!(
        stored.get(&secret_field).is_none(),
        "the secret value never enters the JSONB column"
    );
    assert_eq!(bindings, 1, "the secret binding survives the response path");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
