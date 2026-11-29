//! PIP-368: per-entity custom-field reveal and custom-field subject relations
//! are bounded by the caller's canonical typed `Read × Inventory` row scope, not
//! by an attribute-less coarse preflight and not by the `Secret` grant alone.
//!
//! Every case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`). Policies
//! are authored through the public access-control API; the managed secret uses
//! the production custom-field services, never a dummy cipher.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header::CACHE_CONTROL};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SECRET_VALUE: &str = "pip368-managed-secret-value";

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

async fn create_policy(app: &Router, admin: &str, body: Value) -> TestResult<Uuid> {
    let payload = serde_json::to_string(&body)?;
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!(
            "policy create answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    let id = value["id"].as_str().ok_or("created policy id")?;
    Ok(Uuid::parse_str(id)?)
}

async fn update_policy(app: &Router, admin: &str, id: Uuid, body: Value) -> TestResult {
    let payload = serde_json::to_string(&body)?;
    let (status, bytes) = common::request_with_auth(
        app,
        "PUT",
        &format!("/api/v1/admin/access-control/policies/{id}"),
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!(
            "policy update answered {status}: {}",
            String::from_utf8_lossy(&bytes)
        )
        .into());
    }
    Ok(())
}

fn grant(
    user: Uuid,
    name: &str,
    actions: &[&str],
    resources: &[String],
    constraints: Value,
) -> Value {
    let mut body = json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true
    });
    if !constraints.is_null() {
        body["constraints"] = constraints;
    }
    body
}

fn deny(
    user: Uuid,
    name: &str,
    actions: &[&str],
    resources: &[String],
    constraints: Value,
) -> Value {
    let mut body = grant(user, name, actions, resources, constraints);
    body["effect"] = json!("deny");
    body
}

async fn seed_site(pool: &PgPool, prefix: &str, status: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, '', '', '', '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .bind(status)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_device_role(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let role_id = Uuid::now_v7();
    let name = format!("{prefix}-role-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_devicerole (id, custom_field_data, name, slug, color, vm_role, \
         description, level, lft, rght, tree_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '9e9e9e', false, '', 0, 0, 0, 0, '')",
    )
    .bind(role_id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(role_id)
}

/// A managed secret definition on the Site content type, created through the
/// production definition service (same fixture shape the typed Site suite uses).
async fn seed_secret_definition(state: &piping_backend::app::AppState, field: &str) -> TestResult {
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'site'",
    )
    .fetch_one(&state.db_pool)
    .await?;
    state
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
            is_secret: true,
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

/// Store the managed secret value on one Site row through the production value
/// services, so the reveal path resolves the real persisted value.
async fn seed_site_secret(
    state: &piping_backend::app::AppState,
    site: Uuid,
    field: &str,
) -> TestResult {
    let mut set = Map::new();
    set.insert(field.to_owned(), json!(SECRET_VALUE));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token("dcim.site", &set, Default::default())
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(site, outcome.secret_intents)
        .await?;
    Ok(())
}

async fn reveal_status(app: &Router, cookie: &str, site: Uuid) -> TestResult<StatusCode> {
    let (status, _) = common::request_with_auth(
        app,
        "POST",
        &format!("/api/v1/inventory/sites/{site}/custom-fields/reveal"),
        None,
        Some(cookie),
        None,
    )
    .await?;
    Ok(status)
}

/// The reveal status and, on success only, the parsed body. A non-success answer
/// carries no body, so a failing receipt can never print a revealed value.
async fn reveal_response(
    app: &Router,
    cookie: &str,
    site: Uuid,
) -> TestResult<(StatusCode, Value)> {
    let (status, bytes) = common::request_with_auth(
        app,
        "POST",
        &format!("/api/v1/inventory/sites/{site}/custom-fields/reveal"),
        None,
        Some(cookie),
        None,
    )
    .await?;
    if status != StatusCode::OK {
        return Ok((status, Value::Null));
    }
    Ok((status, serde_json::from_slice(&bytes)?))
}

/// Compare a revealed field with the managed value without printing either side.
fn assert_revealed_secret(body: &Value, field: &str) {
    assert!(
        body["custom_fields"][field] == json!(SECRET_VALUE),
        "Managed secret mismatch"
    );
}

async fn reveal_entity_status(
    app: &Router,
    cookie: &str,
    entity: &str,
    id: Uuid,
) -> TestResult<StatusCode> {
    let (status, _) = common::request_with_auth(
        app,
        "POST",
        &format!("/api/v1/inventory/{entity}/{id}/custom-fields/reveal"),
        None,
        Some(cookie),
        None,
    )
    .await?;
    Ok(status)
}

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

async fn seed_device_type(pool: &PgPool, manufacturer_id: Uuid, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let suffix = unique_suffix();
    let model = format!("{prefix}-{suffix}");
    sqlx::query(
        "INSERT INTO dcim_devicetype (id, custom_field_data, model, slug, manufacturer_id, \
         part_number, u_height, is_full_depth, front_image, rear_image, comments, description, \
         console_port_template_count, console_server_port_template_count, \
         power_port_template_count, power_outlet_template_count, interface_template_count, \
         front_port_template_count, rear_port_template_count, device_bay_template_count, \
         module_bay_template_count, inventory_item_template_count, device_count, \
         exclude_from_utilization) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, '', 1.0, false, '', '', '', '', \
                 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, false)",
    )
    .bind(id)
    .bind(&model)
    .bind(&model)
    .bind(manufacturer_id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn seed_manufacturer(pool: &PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO dcim_manufacturer (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', '')",
    )
    .bind(id)
    .bind(&name)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

fn encode_query(raw: &str) -> String {
    raw.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

async fn subject_status(app: &Router, cookie: &str, subject: Value) -> TestResult<StatusCode> {
    let query = encode_query(&serde_json::to_string(&subject)?);
    let (status, _) = common::request_with_auth(
        app,
        "GET",
        &format!("/api/v1/custom-fields?subject={query}"),
        None,
        Some(cookie),
        None,
    )
    .await?;
    Ok(status)
}

/// A coarse read grant plus a `Secret` grant reveals the managed value, and the
/// reveal is answered out of cache.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn coarse_read_and_secret_reveals_the_managed_value() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_visibility", 8).await?;
    let pool = harness.state.db_pool.clone();
    let site = seed_site(&pool, "pip368-cf-allow", "active").await?;
    let field = format!("pip368_cf_secret_{}", unique_suffix());
    seed_secret_definition(&harness.state, &field).await?;
    seed_site_secret(&harness.state, site, &field).await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cf-allow").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf read",
            &["READ"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf secret",
            &["SECRET"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let path = format!("/api/v1/inventory/sites/{site}/custom-fields/reveal");
    let request = Request::builder()
        .method("POST")
        .uri(&path)
        .header("cookie", &cookie)
        .body(Body::empty())?;
    let response = harness.app.clone().oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::OK, "reveal status");
    assert_eq!(
        response
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "a reveal must never be cached"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_revealed_secret(&body, &field);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A broad read narrowed by a typed deny hides the row's custom fields even when
/// the caller also holds a coarse `Secret` grant, and no value or existence hint
/// escapes: the reveal answers exactly like a missing entity.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_inventory_deny_hides_the_row_even_with_coarse_secret() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_visibility", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed_site = seed_site(&pool, "pip368-cf-typed-allowed", "active").await?;
    let denied_site = seed_site(&pool, "pip368-cf-typed-denied", "planned").await?;
    let field = format!("pip368_cf_typed_{}", unique_suffix());
    seed_secret_definition(&harness.state, &field).await?;
    seed_site_secret(&harness.state, allowed_site, &field).await?;
    seed_site_secret(&harness.state, denied_site, &field).await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cf-typed").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf read",
            &["READ"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf secret",
            &["SECRET"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        deny(
            user,
            "pip368 cf typed deny",
            &["READ"],
            &[],
            json!({"attributes": {"object_type": "dcim.site", "status": "planned"}}),
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    assert_eq!(
        reveal_status(&harness.app, &cookie, denied_site).await?,
        StatusCode::NOT_FOUND,
        "a typed read deny must hide the row even with a coarse Secret grant"
    );
    let (status, revealed) = reveal_response(&harness.app, &cookie, allowed_site).await?;
    assert_eq!(status, StatusCode::OK, "allowed site reveal status");
    assert_revealed_secret(&revealed, &field);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// An object-scoped read grant is sufficient on its own: the reveal no longer
/// requires a coarse collection preflight, and another object stays hidden.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn object_scoped_read_allow_reveals_without_a_coarse_grant() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_visibility", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed_site = seed_site(&pool, "pip368-cf-scoped", "active").await?;
    let other_site = seed_site(&pool, "pip368-cf-other", "active").await?;
    let field = format!("pip368_cf_scoped_{}", unique_suffix());
    seed_secret_definition(&harness.state, &field).await?;
    seed_site_secret(&harness.state, allowed_site, &field).await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cf-scoped").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf object read",
            &["READ"],
            &[format!("inventory:{allowed_site}")],
            Value::Null,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf secret",
            &["SECRET"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let (status, revealed) = reveal_response(&harness.app, &cookie, allowed_site).await?;
    assert_eq!(status, StatusCode::OK, "object-scoped reveal status");
    assert_revealed_secret(&revealed, &field);
    assert_eq!(
        reveal_status(&harness.app, &cookie, other_site).await?,
        StatusCode::NOT_FOUND,
        "an object-scoped read must not reach another entity"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A host entity also respects the connection-target boundary the host lists
/// apply: the reveal is hidden while the caller's connection-target read names
/// another role, and appears once it names the host's role.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn host_reveal_respects_the_connection_target_boundary() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_visibility", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (device, _name) = common::seed_device(&pool, "pip368-cf-host").await?;
    let device_role: Uuid = sqlx::query_scalar("SELECT role_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&pool)
        .await?;
    let other_role = seed_device_role(&pool, "pip368-cf-host").await?;
    let (user, username) = seed_restricted_user(&pool, "pip368-cf-host").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf read",
            &["READ"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf secret",
            &["SECRET"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    let policy = create_policy(
        &harness.app,
        &harness.cookie,
        json!({
            "name": "pip368 cf host read",
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["connection_target"],
            "resources": ["*"],
            "constraints": {"attributes": {"role_id": other_role.to_string()}},
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let path = format!("/api/v1/inventory/devices/{device}/custom-fields/reveal");
    let (status, _) =
        common::request_with_auth(&harness.app, "POST", &path, None, Some(&cookie), None).await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a host outside the connection-target scope must not reveal its fields"
    );

    update_policy(
        &harness.app,
        &harness.cookie,
        policy,
        json!({
            "name": "pip368 cf host read",
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["connection_target"],
            "resources": ["*"],
            "constraints": {"attributes": {"role_id": device_role.to_string()}},
            "subjects": [format!("user:{user}")],
            "enabled": true
        }),
    )
    .await?;
    let (status, _) =
        common::request_with_auth(&harness.app, "POST", &path, None, Some(&cookie), None).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "naming the host's own role admits it"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A custom-field subject names relations, and every relation is read through
/// the caller's typed Inventory row boundary.
///
/// Two different gates decide: a **typed attribute** deny narrows rows, so a
/// hidden relation reaches the relation row predicate and answers 404 while the
/// admitted relation stays 200; an **object-resource** deny additionally vetoes
/// the collection-wide definition gate (`api/permission_helpers.rs`), which is a
/// different outcome and is asserted separately.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn subject_relation_selector_scopes_relations_not_the_collection() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_visibility", 8).await?;
    let pool = harness.state.db_pool.clone();
    let allowed_site = seed_site(&pool, "pip368-cf-subject-allowed", "active").await?;
    let planned_site = seed_site(&pool, "pip368-cf-subject-planned", "planned").await?;
    let absent_site = Uuid::now_v7();
    let absent_role = Uuid::now_v7();
    let (user, username) = seed_restricted_user(&pool, "pip368-cf-subject").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf read",
            &["READ"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    assert_eq!(
        subject_status(
            &harness.app,
            &cookie,
            json!({"content_type": "dcim.device", "site_id": allowed_site.to_string()}),
        )
        .await?,
        StatusCode::OK,
        "an admitted site relation keeps the selector usable"
    );
    assert_eq!(
        subject_status(
            &harness.app,
            &cookie,
            json!({"content_type": "dcim.device", "site_id": absent_site.to_string()}),
        )
        .await?,
        StatusCode::NOT_FOUND,
        "the relation read reports an unresolvable row exactly like a missing one"
    );
    assert_eq!(
        subject_status(
            &harness.app,
            &cookie,
            json!({
                "content_type": "dcim.device",
                "site_id": allowed_site.to_string(),
                "device_role_id": absent_role.to_string()
            }),
        )
        .await?,
        StatusCode::NOT_FOUND,
        "every relation of the subject is resolved through the same row boundary"
    );

    // A typed attribute deny narrows the row set only: it does not match the
    // collection gate (no object resource is named), so the admitted relation
    // stays usable and the planned site relation is hidden by the same predicate
    // the native Site read uses.
    create_policy(
        &harness.app,
        &harness.cookie,
        deny(
            user,
            "pip368 cf typed site deny",
            &["READ"],
            &[],
            json!({"attributes": {"object_type": "dcim.site", "status": "planned"}}),
        ),
    )
    .await?;
    assert_eq!(
        subject_status(
            &harness.app,
            &cookie,
            json!({"content_type": "dcim.device", "site_id": planned_site.to_string()}),
        )
        .await?,
        StatusCode::NOT_FOUND,
        "a typed attribute deny hides the planned site relation at the row boundary"
    );
    assert_eq!(
        subject_status(
            &harness.app,
            &cookie,
            json!({"content_type": "dcim.device", "site_id": allowed_site.to_string()}),
        )
        .await?,
        StatusCode::OK,
        "a typed attribute deny must not veto the collection or the admitted relation"
    );

    // An object-resource deny names no id that could prove the operation outside
    // its scope, so it vetoes the collection gate before any relation resolves.
    let vetoed_role = Uuid::now_v7();
    create_policy(
        &harness.app,
        &harness.cookie,
        deny(
            user,
            "pip368 cf object-resource deny",
            &["READ"],
            &[format!("inventory:{vetoed_role}")],
            Value::Null,
        ),
    )
    .await?;
    assert_eq!(
        subject_status(
            &harness.app,
            &cookie,
            json!({"content_type": "dcim.device", "site_id": allowed_site.to_string()}),
        )
        .await?,
        StatusCode::FORBIDDEN,
        "an object-resource deny vetoes the collection gate (api/permission_helpers.rs)"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A stored policy that denies `Secret` on a stored identity attribute keeps
/// firing after the projection moved to explicit, verified columns.
///
/// Such a policy is NOT authorable through the public policy API: an Inventory
/// attribute constraint must carry `object_type`, and the named type must have a
/// typed scoping that includes the policy action, while `device_type`/
/// `device_role` are coarse types with no `secret` typed action. It is therefore
/// seeded directly as a labelled legacy fixture, with the policy cache bumped.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn legacy_stored_secret_attribute_deny_still_fires() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_visibility", 8).await?;
    let pool = harness.state.db_pool.clone();
    let (denied_device, _) = common::seed_device(&pool, "pip368-cf-legacy").await?;
    let denied_device_type: Uuid =
        sqlx::query_scalar("SELECT device_type_id FROM dcim_device WHERE id = $1")
            .bind(denied_device)
            .fetch_one(&pool)
            .await?;
    let denied_manufacturer: Uuid =
        sqlx::query_scalar("SELECT manufacturer_id FROM dcim_devicetype WHERE id = $1")
            .bind(denied_device_type)
            .fetch_one(&pool)
            .await?;
    let denied_role: Uuid = sqlx::query_scalar("SELECT role_id FROM dcim_device WHERE id = $1")
        .bind(denied_device)
        .fetch_one(&pool)
        .await?;
    let denied_role_name: String =
        sqlx::query_scalar("SELECT name FROM dcim_devicerole WHERE id = $1")
            .bind(denied_role)
            .fetch_one(&pool)
            .await?;
    let control_manufacturer = seed_manufacturer(&pool, "pip368-cf-legacy-control").await?;
    let control_device_type =
        seed_device_type(&pool, control_manufacturer, "pip368-cf-legacy-control").await?;
    let control_role = seed_device_role(&pool, "pip368-cf-legacy-control").await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-cf-legacy").await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf legacy read",
            &["READ"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    create_policy(
        &harness.app,
        &harness.cookie,
        grant(
            user,
            "pip368 cf legacy secret",
            &["SECRET"],
            &["*".to_owned()],
            Value::Null,
        ),
    )
    .await?;
    // Legacy stored policies: pre-`object_type` Inventory attribute denies.
    for (name, constraints) in [
        (
            "pip368 cf legacy manufacturer deny",
            json!({"attributes": {"manufacturer_id": denied_manufacturer.to_string()}}),
        ),
        (
            "pip368 cf legacy role-name deny",
            json!({"attributes": {"name": denied_role_name}}),
        ),
    ] {
        sqlx::query(
            "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
             subjects, resources, enabled) \
             VALUES ($1, $2, 'deny', '[\"SECRET\"]'::jsonb, '[\"INVENTORY\"]'::jsonb, $3, $4, \
                     '[]'::jsonb, true)",
        )
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(constraints)
        .bind(json!([format!("user:{user}")]))
        .execute(&pool)
        .await?;
    }
    bump_policy_cache().await?;
    let cookie = login(&harness.app, &username).await?;

    assert_eq!(
        reveal_entity_status(&harness.app, &cookie, "device_types", denied_device_type).await?,
        StatusCode::FORBIDDEN,
        "a stored Secret deny on a projected stored attribute must keep firing"
    );
    assert_eq!(
        reveal_entity_status(&harness.app, &cookie, "device_types", control_device_type).await?,
        StatusCode::OK,
        "the allowed control type must stay revealable"
    );
    assert_eq!(
        reveal_entity_status(&harness.app, &cookie, "device_roles", denied_role).await?,
        StatusCode::FORBIDDEN,
        "a stored Secret deny on the stored role name must keep firing"
    );
    assert_eq!(
        reveal_entity_status(&harness.app, &cookie, "device_roles", control_role).await?,
        StatusCode::OK,
        "the allowed control role must stay revealable"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

const DEFINITIONS: &str = "/api/v1/custom-fields";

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

/// Admin custom-field definition CRUD is a native inventory-source write. The
/// owning transaction must carry canonical provenance so migration 0048's
/// capture triggers accept it and record the change, while the object-type
/// mappings and applicability selectors survive both an update and the delete.
/// An authenticated caller without the admin action writes neither a definition
/// nor a captured change.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn admin_definition_crud_captures_native_provenance() -> TestResult {
    let harness = isolated_app::harness("pip368_cf_admin_crud", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let name = format!("p368cfcrud_{suffix}");

    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'site'",
    )
    .fetch_one(&pool)
    .await?;
    // A real applicability target; site types are not inventory-captured rows.
    let site_type = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_sitetype (id,name,slug) VALUES ($1,$2,$2)")
        .bind(site_type)
        .bind(format!("p368cfcrud-type-{suffix}"))
        .execute(&pool)
        .await?;
    let admin_id: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&pool)
        .await?;

    let (outsider, outsider_name) = seed_restricted_user(&pool, "pip368-cfcrud").await?;
    let _ = outsider;
    let outsider_cookie = login(&harness.app, &outsider_name).await?;

    let payload = json!({
        "name": name,
        "label": format!("{name}-label"),
        "field_type": "text",
        "object_types": [content_type_id.to_string()],
        "applicability": {"site_type_ids": [site_type.to_string()]},
    });

    // An authenticated caller without the definition action is refused before
    // any row or captured change exists.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "POST",
        DEFINITIONS,
        Some(payload.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin create denied");
    let definitions: i64 = sqlx::query_scalar("SELECT count(*) FROM custom_field WHERE name = $1")
        .bind(&name)
        .fetch_one(&pool)
        .await?;
    let captures: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_captured_change WHERE source_entity = 'extras.custom-fields' \
         AND final_state->>'name' = $1",
    )
    .bind(&name)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (definitions, captures),
        (0, 0),
        "denied create has no effects"
    );

    // The real admin router path creates the definition and its mapping.
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        DEFINITIONS,
        Some(payload.clone()),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "admin create: {created}");
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let mut scopes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    scopes.sort();
    assert_eq!(scopes, vec![content_type_id], "object-type mapping stored");
    let selectors: Vec<Uuid> = sqlx::query_scalar(
        "SELECT site_type_id FROM custom_field_site_type_selector WHERE custom_field_id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(selectors, vec![site_type], "applicability selector stored");
    let created_capture: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT operation, actor_id FROM sync_captured_change \
         WHERE source_entity = 'extras.custom-fields' AND local_id = $1 AND origin = 'native'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        created_capture,
        ("insert".to_string(), Some(admin_id)),
        "the create is captured as a native admin change"
    );

    // Unauthorized update/delete leave the definition and its capture untouched.
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "PATCH",
        &format!("{DEFINITIONS}/{id}"),
        Some(json!({"label": "denied-label"})),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin update denied");
    let (status, _) = request(
        &harness.app,
        &outsider_cookie,
        "DELETE",
        &format!("{DEFINITIONS}/{id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "non-admin delete denied");
    let (label, unauthorized_captures): (String, i64) = sqlx::query_as(
        "SELECT label, (SELECT count(*) FROM sync_captured_change \
          WHERE source_entity = 'extras.custom-fields' AND local_id = $1 \
            AND operation IN ('update','delete')) \
         FROM custom_field WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        label,
        format!("{name}-label"),
        "denied update changed nothing"
    );
    assert_eq!(unauthorized_captures, 0, "denied writes capture nothing");

    // An admin label update keeps the mapping and selector and captures natively.
    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &format!("{DEFINITIONS}/{id}"),
        Some(json!({"label": format!("{name}-updated")})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin update: {updated}");
    assert_eq!(updated["label"], json!(format!("{name}-updated")));
    let scopes: Vec<Uuid> = sqlx::query_scalar(
        "SELECT content_type_id FROM custom_field_object_type WHERE custom_field_id = $1",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(scopes, vec![content_type_id], "update keeps the mapping");
    let selectors: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM custom_field_site_type_selector \
         WHERE custom_field_id = $1 AND site_type_id = $2",
    )
    .bind(id)
    .bind(site_type)
    .fetch_one(&pool)
    .await?;
    assert_eq!(selectors, 1, "update keeps the applicability selector");
    let update_capture: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT operation, actor_id FROM sync_captured_change \
         WHERE source_entity = 'extras.custom-fields' AND local_id = $1 AND operation = 'update' \
           AND origin = 'native'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(update_capture, ("update".to_string(), Some(admin_id)));

    // The admin delete removes the definition, its mapping and selectors. The
    // mapped case must now journal the canonical `delete` with the true owner
    // preimage: 0049 fills first_preimage from the parent OLD when the junction
    // capture created the row during the FK cascade. A create+delete in one
    // transaction must still stay `noop`; that control lives in the dedicated
    // capture test.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{DEFINITIONS}/{id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "admin delete");
    let remaining: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM custom_field WHERE id = $1), \
                (SELECT count(*) FROM custom_field_object_type WHERE custom_field_id = $1), \
                (SELECT count(*) FROM custom_field_site_type_selector WHERE custom_field_id = $1)",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        remaining,
        (0, 0, 0),
        "delete removes the definition and mappings"
    );
    let delete_journal: (i64, bool) = sqlx::query_as(
        "SELECT count(*), bool_and(actor_id = $2) FROM sync_captured_change \
         WHERE source_entity = 'extras.custom-fields' AND local_id = $1 AND origin = 'native'",
    )
    .bind(id)
    .bind(admin_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        delete_journal,
        (3, true),
        "insert, update and delete transactions are all journaled by the admin"
    );
    let mapped_delete: (String, bool, bool, bool) = sqlx::query_as(
        "SELECT operation, first_preimage IS NOT NULL, final_state IS NULL, \
                has_junction_changes \
         FROM sync_captured_change \
         WHERE source_entity = 'extras.custom-fields' AND local_id = $1 \
           AND operation = 'delete' AND origin = 'native'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        mapped_delete,
        ("delete".to_string(), true, true, true),
        "mapped delete keeps the real parent preimage and empty final state"
    );
    let mapped_membership: bool = sqlx::query_scalar(
        "SELECT junction_preimages ? 'object_types' AND junction_final_states ? 'object_types' \
         FROM sync_captured_change \
         WHERE source_entity = 'extras.custom-fields' AND local_id = $1 \
           AND operation = 'delete' AND origin = 'native'",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert!(
        mapped_membership,
        "mapped delete keeps the junction preimage"
    );

    // A definition without an object-type scope has no junction rows, so the same
    // admin delete must produce the canonical `delete` operation.
    let plain_name = format!("{name}_plain");
    let (status, plain) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        DEFINITIONS,
        Some(json!({
            "name": plain_name,
            "label": plain_name,
            "field_type": "text",
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "plain create: {plain}");
    let plain_id = Uuid::parse_str(plain["id"].as_str().ok_or("plain id")?)?;
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{DEFINITIONS}/{plain_id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "plain delete");
    let plain_delete: (String, Option<Uuid>) = sqlx::query_as(
        "SELECT operation, actor_id FROM sync_captured_change \
         WHERE source_entity = 'extras.custom-fields' AND local_id = $1 AND operation = 'delete' \
           AND origin = 'native'",
    )
    .bind(plain_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(plain_delete, ("delete".to_string(), Some(admin_id)));

    isolated_app::shutdown(harness).await?;
    Ok(())
}
