//! PIP-368: Site mutations authorize the persisted object and their effective
//! postimage inside the writer's own transaction.
//!
//! Every case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`).
//!
//! Resource-id scoped policies are seeded as they are authorable today through
//! the public policy API. Case `site_update_authorizes_locked_preimage_and_
//! effective_postimage` injects typed attribute constraints directly into
//! `rbac_policy`: Site mutation scoping is still `TypedScoping::ReadOnly`, so
//! typed mutation policies cannot be authored through the public API yet. Those
//! direct seeds prove the in-transaction evaluator only, and the policy cache
//! generation is bumped afterwards.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, request_with_auth,
    unique_suffix,
};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct RestrictedSession {
    role: Uuid,
    cookie: String,
}

async fn seed_site(
    harness: &isolated_app::Harness,
    name: &str,
    status: &str,
    tenant_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id, custom_field_data, name, slug, status, tenant_id, facility, \
         description, physical_address, shipping_address, comments) \
         VALUES ($1, '{}', $2, $2, $3, $4, '', '', '', '', '')",
    )
    .bind(id)
    .bind(name)
    .bind(status)
    .bind(tenant_id)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

async fn seed_tenant(harness: &isolated_app::Harness, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}', $2, $2, '', '')",
    )
    .bind(id)
    .bind(name)
    .execute(&harness.state.db_pool)
    .await?;
    Ok(id)
}

/// A local user with no policy grants of its own. Policies are attached to the
/// fresh role by [`add_policy`].
async fn seed_restricted_session(harness: &isolated_app::Harness) -> TestResult<RestrictedSession> {
    let pool = &harness.state.db_pool;
    let user = Uuid::now_v7();
    let username = format!("pip368-sites-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_role (id, name, description) VALUES ($1, $2, NULL)")
        .bind(role)
        .bind(format!("pip368-sites-{role}"))
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id, user_id, group_id, role_id) \
         VALUES ($1, $2, NULL, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(pool)
    .await?;
    let cookie = login_and_get_cookie(&harness.app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted login failed")?;
    Ok(RestrictedSession { role, cookie })
}

/// Create one resource-scoped policy through the public admin API, the same
/// authoring path a non-admin operator uses. The write invalidates the policy
/// cache itself.
async fn add_policy(
    harness: &isolated_app::Harness,
    role: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
) -> TestResult {
    let (status, body) = json_request(
        harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        json!({
            "name": format!("pip368-sites-{}", unique_suffix()),
            "description": null,
            "effect": effect,
            "actions": actions,
            "resource_types": ["INVENTORY"],
            "resources": resources,
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "enabled": true,
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

/// Direct SQL seed for a typed attribute constraint. Site mutation scoping is
/// still `TypedScoping::ReadOnly`, so this policy shape cannot be authored
/// through the public API yet; the caller must bump the cache generation after
/// seeding.
async fn add_typed_policy(
    pool: &PgPool,
    role: Uuid,
    effect: &str,
    actions: Value,
    resources: Value,
    constraints: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip368-sites-typed-{}", unique_suffix()))
    .bind(effect)
    .bind(actions)
    .bind(json!(["INVENTORY"]))
    .bind(constraints)
    .bind(json!([format!("role:{role}")]))
    .bind(resources)
    .execute(pool)
    .await?;
    Ok(())
}

/// Policies are cached behind a Redis generation key; a direct SQL seed bypasses
/// the admin API's invalidation. The isolated harness owns Redis database 8.
async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

async fn json_request(
    harness: &isolated_app::Harness,
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.to_string();
    let (status, bytes) = request(&harness.app, method, path, Some(&payload), cookie).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn site_name_and_status(
    harness: &isolated_app::Harness,
    id: Uuid,
) -> TestResult<(String, String)> {
    let row: (String, String) = sqlx::query_as("SELECT name, status FROM dcim_site WHERE id = $1")
        .bind(id)
        .fetch_one(&harness.state.db_pool)
        .await?;
    Ok(row)
}

async fn site_count(harness: &isolated_app::Harness, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name = $1")
            .bind(name)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

async fn create_admin_token(harness: &isolated_app::Harness) -> TestResult<(String, Uuid)> {
    let (status, body) = json_request(
        harness,
        "POST",
        "/api/v1/user/settings/api-tokens",
        json!({
            "name": format!("pip368-sites-{}", unique_suffix()),
            "scopes": [{
                "action": "create",
                "resource_type": "inventory",
                "resource_pattern": "*",
            }],
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "API token creation status");
    let value = body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let id = Uuid::parse_str(value.split('_').nth(1).ok_or("token id")?)?;
    Ok((value, id))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_update_and_delete_authorize_the_persisted_object() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_write", 8).await?;
    let suffix = unique_suffix();
    let allowed = seed_site(&harness, &format!("allowed-{suffix}"), "active", None).await?;
    let denied = seed_site(&harness, &format!("denied-{suffix}"), "active", None).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{allowed}")]),
    )
    .await?;

    let denied_body = json!({"name": format!("denied-rename-{suffix}")});
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{denied}"),
        denied_body,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (name, status_value) = site_name_and_status(&harness, denied).await?;
    assert_eq!(name, format!("denied-{suffix}"));
    assert_eq!(status_value, "active");

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/sites/{denied}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(site_count(&harness, &format!("denied-{suffix}")).await?, 1);

    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{allowed}"),
        json!({"name": format!("allowed-rename-{suffix}")}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (name, _) = site_name_and_status(&harness, allowed).await?;
    assert_eq!(name, format!("allowed-rename-{suffix}"));

    let (status, body) = json_request(
        &harness,
        "DELETE",
        &format!("/api/v1/inventory/sites/{allowed}"),
        Value::Null,
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        site_count(&harness, &format!("allowed-rename-{suffix}")).await?,
        0
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_update_authorizes_locked_preimage_and_effective_postimage() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_write", 8).await?;
    let suffix = unique_suffix();
    let active = seed_site(&harness, &format!("active-{suffix}"), "active", None).await?;
    let locked = seed_site(&harness, &format!("locked-{suffix}"), "locked", None).await?;
    let session = seed_restricted_session(&harness).await?;
    let pool = &harness.state.db_pool;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
    )
    .await?;
    // Direct fixture: typed Site mutation constraints are not authorable through
    // the public policy API while the matrix scoping stays `ReadOnly`.
    add_typed_policy(
        pool,
        session.role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "dcim.site", "status": "planned"}}),
    )
    .await?;
    add_typed_policy(
        pool,
        session.role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "dcim.site", "status": "locked"}}),
    )
    .await?;
    bump_policy_cache().await?;

    // The postimage denies the move even though the persisted preimage allowed it.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{active}"),
        json!({"name": format!("escape-{suffix}"), "status": "planned"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (name, status_value) = site_name_and_status(&harness, active).await?;
    assert_eq!(name, format!("active-{suffix}"));
    assert_eq!(status_value, "active");

    // The preimage denies leaving a locked row even though the postimage would
    // pass a status-based allow.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{locked}"),
        json!({"name": format!("unlock-{suffix}"), "status": "active"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (_, status_value) = site_name_and_status(&harness, locked).await?;
    assert_eq!(status_value, "locked");

    // Control: a same-status metadata write still passes both legs.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{active}"),
        json!({"name": format!("metadata-{suffix}"), "status": "active"}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_update_checks_only_attached_or_moved_references() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_write", 8).await?;
    let suffix = unique_suffix();
    let tenant = seed_tenant(&harness, &format!("tenant-a-{suffix}")).await?;
    let other = seed_tenant(&harness, &format!("tenant-b-{suffix}")).await?;
    let site = seed_site(
        &harness,
        &format!("referenced-{suffix}"),
        "active",
        Some(tenant),
    )
    .await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{site}")]),
    )
    .await?;

    // Unchanged tenant: a metadata write must not demand read authority on it.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site}"),
        json!({"name": format!("metadata-{suffix}"), "tenant_id": tenant}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Moving to a tenant the caller cannot read is refused, without persistence.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site}"),
        json!({"name": format!("moved-{suffix}"), "tenant_id": other}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let persisted_tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM dcim_site WHERE id = $1")
            .bind(site)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(persisted_tenant, Some(tenant));

    // Granting read on the target makes the same move succeed.
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{other}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site}"),
        json!({"name": format!("moved-{suffix}"), "tenant_id": other}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A readable id with no persisted row is a validation failure, not a policy
    // decision: the existence check runs against the referenced table.
    let phantom = Uuid::now_v7();
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{phantom}")]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site}"),
        json!({"name": format!("phantom-{suffix}"), "tenant_id": phantom}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let persisted_tenant: Option<Uuid> =
        sqlx::query_scalar("SELECT tenant_id FROM dcim_site WHERE id = $1")
            .bind(site)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(persisted_tenant, Some(other));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_create_and_bulk_authorize_candidates_and_references() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_write", 8).await?;
    let suffix = unique_suffix();
    let tenant = seed_tenant(&harness, &format!("create-tenant-{suffix}")).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
    )
    .await?;

    let denied_name = format!("create-denied-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": denied_name, "tenant_id": tenant}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(site_count(&harness, &denied_name).await?, 0);

    let allowed_name = format!("create-allowed-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": allowed_name}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let bulk_allowed = format!("bulk-allowed-{suffix}");
    let bulk_denied = format!("bulk-denied-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites/bulk",
        json!({"items": [
            {"name": bulk_allowed},
            {"name": bulk_denied, "tenant_id": tenant},
        ]}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    let errors = body["errors"].as_array().ok_or("errors")?;
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0]["index"], json!(2));
    assert_eq!(site_count(&harness, &bulk_allowed).await?, 1);
    assert_eq!(site_count(&harness, &bulk_denied).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn denied_site_update_keeps_row_custom_fields_and_secret() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_write", 8).await?;
    let suffix = unique_suffix();
    let site = seed_site(&harness, &format!("secret-{suffix}"), "active", None).await?;
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'site'",
    )
    .fetch_one(&harness.state.db_pool)
    .await?;
    let field = format!("pip368_secret_{suffix}");
    harness
        .state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.clone(),
            label: field.clone(),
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
    let mut set = Map::new();
    set.insert(field.clone(), json!("original-secret"));
    let outcome = harness
        .state
        .services
        .custom_field_values
        .write_for_entity_token("dcim.site", &set, Default::default())
        .await?;
    harness
        .state
        .services
        .custom_field_values
        .apply_secret_intents(site, outcome.secret_intents)
        .await?;
    assert_eq!(
        harness
            .state
            .services
            .custom_field_values
            .reveal_secret(site, &field)
            .await?,
        Some("original-secret".to_owned())
    );
    let before_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_site WHERE id = $1")
            .bind(site)
            .fetch_one(&harness.state.db_pool)
            .await?;

    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{site}")]),
    )
    .await?;
    // Direct fixture: typed Site mutation constraints are not authorable yet.
    add_typed_policy(
        &harness.state.db_pool,
        session.role,
        "deny",
        json!(["UPDATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "dcim.site", "status": "planned"}}),
    )
    .await?;
    bump_policy_cache().await?;

    let mut changed = Map::new();
    changed.insert(field.clone(), json!("changed-secret"));
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site}"),
        json!({
            "name": format!("denied-{suffix}"),
            "status": "planned",
            "custom_fields": changed,
        }),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (name, status_value) = site_name_and_status(&harness, site).await?;
    assert_eq!(name, format!("secret-{suffix}"));
    assert_eq!(status_value, "active");
    let after_custom_fields: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_site WHERE id = $1")
            .bind(site)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(after_custom_fields, before_custom_fields);
    assert_eq!(
        harness
            .state
            .services
            .custom_field_values
            .reveal_secret(site, &field)
            .await?,
        Some("original-secret".to_owned())
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_waiting_writer_observes_a_revoked_token() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_write", 8).await?;
    let suffix = unique_suffix();
    let (token, token_id) = create_admin_token(&harness).await?;

    // Populate the ordinary request path and prove the token works before it is
    // revoked while the next write waits.
    let preflight_name = format!("token-before-{suffix}");
    let payload = json!({"name": preflight_name}).to_string();
    let (status, bytes) = request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&payload),
        None,
        Some(&token),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let mut holder = harness.state.db_pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let waiting_name = format!("token-after-{suffix}");
    let writer_request = Request::builder()
        .method("POST")
        .uri("/api/v1/inventory/sites")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({"name": waiting_name}).to_string()))?;
    let app: Router = harness.app.clone();
    let writer = tokio::spawn(async move { app.oneshot(writer_request).await });
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&mut *holder)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;

    let affected = sqlx::query(
        "UPDATE auth_user_api_token SET status = 'revoked', revoked_at = now() WHERE id = $1",
    )
    .bind(token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(affected, 1, "token revocation while the writer waits");
    holder.commit().await?;

    let response = tokio::time::timeout(Duration::from_secs(20), writer).await???;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(site_count(&harness, &waiting_name).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_bulk_column_updates_and_delete_preserve_per_item_denials() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_bulk", 8).await?;
    let suffix = unique_suffix();
    let allowed = seed_site(&harness, &format!("bulk-allowed-{suffix}"), "active", None).await?;
    let denied = seed_site(&harness, &format!("bulk-denied-{suffix}"), "active", None).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE", "DELETE"]),
        json!(["*"]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "deny",
        json!(["UPDATE", "DELETE"]),
        json!([format!("inventory:{denied}")]),
    )
    .await?;
    let path = "/api/v1/inventory/resources/sites/bulk";
    let items = json!([{"id": allowed}, {"id": denied}]);
    let (status, result) = json_request(
        &harness,
        "POST",
        path,
        json!({"operation": "set_status", "items": items, "params": {"status": "planned"}}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["success_count"], 1);
    assert_eq!(result["failure_count"], 1);
    assert_eq!(result["results"][0]["success"], true);
    assert_eq!(result["results"][1]["success"], false);
    assert_eq!(site_name_and_status(&harness, allowed).await?.1, "planned");
    assert_eq!(site_name_and_status(&harness, denied).await?.1, "active");
    let (status, result) = json_request(
        &harness,
        "POST",
        path,
        json!({"operation": "delete", "items": items}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["success_count"], 1);
    assert_eq!(result["failure_count"], 1);
    assert_eq!(
        site_count(&harness, &format!("bulk-allowed-{suffix}")).await?,
        0
    );
    assert_eq!(
        site_count(&harness, &format!("bulk-denied-{suffix}")).await?,
        1
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_bulk_reference_move_checks_target_read_without_requiring_unchanged_refs() -> TestResult
{
    let harness = isolated_app::harness("pip368_sites_bulk_refs", 8).await?;
    let suffix = unique_suffix();
    let original = seed_tenant(&harness, &format!("original-{suffix}")).await?;
    let visible = seed_tenant(&harness, &format!("visible-{suffix}")).await?;
    let hidden = seed_tenant(&harness, &format!("hidden-{suffix}")).await?;
    let site = seed_site(
        &harness,
        &format!("bulk-refs-{suffix}"),
        "active",
        Some(original),
    )
    .await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["UPDATE"]),
        json!([format!("inventory:{site}")]),
    )
    .await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{visible}")]),
    )
    .await?;
    let path = "/api/v1/inventory/resources/sites/bulk";
    for (tenant, success) in [(original, true), (hidden, false), (visible, true)] {
        let (status, result) = json_request(
            &harness,
            "POST",
            path,
            json!({
                "operation": "assign_tenant", "items": [{"id": site}],
                "params": {"tenant_id": tenant},
            }),
            Some(&session.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["results"][0]["success"], success, "{result}");
        let stored: Option<Uuid> =
            sqlx::query_scalar("SELECT tenant_id FROM dcim_site WHERE id = $1")
                .bind(site)
                .fetch_one(&harness.state.db_pool)
                .await?;
        assert_eq!(
            stored,
            Some(if tenant == visible { visible } else { original })
        );
    }
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_bulk_rejects_both_typed_preimage_and_postimage_escape() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_bulk_typed", 8).await?;
    let suffix = unique_suffix();
    let original = seed_tenant(&harness, &format!("original-{suffix}")).await?;
    let blocked = seed_tenant(&harness, &format!("blocked-{suffix}")).await?;
    let site = seed_site(
        &harness,
        &format!("bulk-postimage-{suffix}"),
        "active",
        Some(original),
    )
    .await?;
    let blocked_site = seed_site(
        &harness,
        &format!("bulk-preimage-{suffix}"),
        "active",
        Some(blocked),
    )
    .await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ", "UPDATE"]),
        json!(["*"]),
    )
    .await?;
    // Mutation authoring is still ReadOnly in the matrix. This fixture exercises
    // the shared evaluator; it does not claim that typed UPDATE is advertised.
    add_typed_policy(
        &harness.state.db_pool,
        session.role,
        "deny",
        json!(["UPDATE"]),
        json!(["*"]),
        json!({"attributes": {"object_type": "dcim.site", "tenant_id": blocked}}),
    )
    .await?;
    bump_policy_cache().await?;
    for (id, destination, expected) in
        [(site, blocked, original), (blocked_site, original, blocked)]
    {
        let (status, result) = json_request(
            &harness, "POST", "/api/v1/inventory/resources/sites/bulk",
            json!({"operation": "assign_tenant", "items": [{"id": id}], "params": {"tenant_id": destination}}),
            Some(&session.cookie),
        ).await?;
        assert_eq!(status, StatusCode::OK, "{result}");
        assert_eq!(result["failure_count"], 1);
        assert_eq!(result["success_count"], 0);
        let stored: Option<Uuid> =
            sqlx::query_scalar("SELECT tenant_id FROM dcim_site WHERE id = $1")
                .bind(id)
                .fetch_one(&harness.state.db_pool)
                .await?;
        assert_eq!(stored, Some(expected));
    }
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_waiting_writer_observes_a_removed_role() -> TestResult {
    let harness = isolated_app::harness("pip368_sites_role_revoke", 8).await?;
    let suffix = unique_suffix();
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["*"]),
    )
    .await?;
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": format!("role-before-{suffix}")}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let mut holder = harness.state.db_pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;
    let name = format!("role-after-{suffix}");
    let writer_request = Request::builder()
        .method("POST")
        .uri("/api/v1/inventory/sites")
        .header("content-type", "application/json")
        .header("cookie", &session.cookie)
        .body(Body::from(json!({"name": name}).to_string()))?;
    let app = harness.app.clone();
    let writer = tokio::spawn(async move { app.oneshot(writer_request).await });
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&mut *holder)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    let affected = sqlx::query("DELETE FROM rbac_role_assignment WHERE role_id = $1")
        .bind(session.role)
        .execute(&mut *holder)
        .await?
        .rows_affected();
    assert_eq!(affected, 1);
    holder.commit().await?;
    let response = tokio::time::timeout(Duration::from_secs(20), writer).await???;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(site_count(&harness, &name).await?, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_create_evaluates_conditional_allow_on_the_candidate_in_single_and_bulk() -> TestResult
{
    let harness = isolated_app::harness("pip368_sites_conditional_create", 8).await?;
    let suffix = unique_suffix();
    let permitted = seed_tenant(&harness, &format!("permitted-{suffix}")).await?;
    let blocked = seed_tenant(&harness, &format!("blocked-{suffix}")).await?;
    let session = seed_restricted_session(&harness).await?;
    add_policy(
        &harness,
        session.role,
        "allow",
        json!(["READ"]),
        json!([format!("inventory:{permitted}")]),
    )
    .await?;
    // The matrix remains ReadOnly until every writer is migrated. Inject the
    // future typed CREATE shape to verify candidate evaluation without claiming
    // that the public authoring endpoint already accepts it.
    add_typed_policy(
        &harness.state.db_pool,
        session.role,
        "allow",
        json!(["CREATE"]),
        json!(["inventory:*"]),
        json!({"attributes": {"object_type": "dcim.site", "tenant_id": permitted}}),
    )
    .await?;
    bump_policy_cache().await?;
    let name = format!("conditional-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": name, "tenant_id": permitted}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let refused = format!("refused-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": refused, "tenant_id": blocked}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(site_count(&harness, &refused).await?, 0);
    let bulk_allowed = format!("conditional-bulk-{suffix}");
    let bulk_refused = format!("refused-bulk-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites/bulk",
        json!({"items": [
            {"name": bulk_allowed, "tenant_id": permitted},
            {"name": bulk_refused, "tenant_id": blocked},
        ]}),
        Some(&session.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 1);
    assert_eq!(body["errors"].as_array().ok_or("errors")?.len(), 1);
    assert_eq!(site_count(&harness, &bulk_allowed).await?, 1);
    assert_eq!(site_count(&harness, &bulk_refused).await?, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}
