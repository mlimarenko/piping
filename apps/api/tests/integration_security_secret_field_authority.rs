//! Generic `/api/v1/secret-fields` authority boundaries.
//!
//! Requires isolated PostgreSQL and Redis; run with
//! `cargo test -p piping-backend --test integration_security_secret_field_authority -- --ignored`.
//! Each forbidden case checks both the status and that no `secret_usage_binding`
//! row appeared, so a denial cannot hide a state change.

mod common;

use axum::Router;
use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, build_test_app_state_with,
    build_test_redis, login_and_get_cookie, request, request_with_auth, seed_device,
    seed_native_proxy_node, unique_suffix,
};
use piping_backend::contexts::sync::domain::{Provider, ProviderType};
use piping_backend::contexts::sync::infrastructure::{ProviderRepository, SqlxProviderRepository};
use piping_inventory_domain::access_control::application::CreateUserApiTokenInput;
use piping_inventory_domain::access_control::domain::{Action, ResourceType, UserApiTokenScope};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const ASSISTANT_INSTANCE_ID: &str = "00000000-0000-7000-8000-000000000001";

struct RestrictedUser {
    id: Uuid,
    cookie: String,
}

async fn create_restricted_user(
    app: &Router,
    pool: &PgPool,
    label: &str,
) -> Result<RestrictedUser, Box<dyn std::error::Error + Send + Sync>> {
    let id = Uuid::now_v7();
    let username = format!("pip637-{label}-{id}");
    let email = format!("{username}@test.local");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(id)
    .bind(&username)
    .bind(&email)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"
        INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at)
        SELECT $1, c.password_hash, now()
        FROM auth_user_credential c
        JOIN identity_user u ON u.id = c.user_id
        WHERE u.username = $2
        "#,
    )
    .bind(id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let cookie = login_and_get_cookie(app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted user login")?;
    Ok(RestrictedUser { id, cookie })
}

async fn invalidate_policy_cache() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut redis = build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

async fn grant(
    pool: &PgPool,
    user_id: Uuid,
    action: &str,
    resource_type: &str,
    resources: &[&str],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::query(
        r#"
        INSERT INTO rbac_policy
            (id, name, effect, actions, resource_types, constraints, subjects, resources, enabled)
        VALUES ($1, $2, 'allow', $3, $4, NULL, $5, $6, true)
        "#,
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip637-{}-{}", unique_suffix(), Uuid::now_v7()))
    .bind(json!([action]))
    .bind(json!([resource_type]))
    .bind(json!([format!("user:{user_id}")]))
    .bind(json!(resources))
    .execute(pool)
    .await?;
    invalidate_policy_cache().await
}

fn apply_payload(
    consumer_type: &str,
    consumer_id: Uuid,
    owner_scope_type: &str,
    owner_scope_id: Uuid,
    field_key: &str,
) -> String {
    json!({
        "consumer_type": consumer_type,
        "consumer_id": consumer_id,
        "owner_scope_type": owner_scope_type,
        "owner_scope_id": owner_scope_id,
        "field_key": field_key,
        "intent": "set",
        "value": "pip637-synthetic-value",
    })
    .to_string()
}

async fn binding_count(
    pool: &PgPool,
    consumer_type: &str,
    consumer_id: Uuid,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding WHERE consumer_type = $1 AND consumer_id = $2",
    )
    .bind(consumer_type)
    .bind(consumer_id)
    .fetch_one(pool)
    .await
}

async fn request_status(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
    cookie: &str,
) -> Result<(StatusCode, Vec<u8>), Box<dyn std::error::Error + Send + Sync>> {
    request(app, method, uri, body, Some(cookie)).await
}

async fn create_personal_set(
    app: &Router,
    cookie: &str,
    protocol: &str,
    name: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let payload = json!({
        "protocol": protocol,
        "name": format!("{name}-{}", unique_suffix()),
        "params": {"credentials": {"username": "operator"}},
        "is_default": true,
    })
    .to_string();
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/credentials",
        Some(&payload),
        Some(cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create personal set: {}",
        String::from_utf8_lossy(&body)
    );
    let created: Value = serde_json::from_slice(&body)?;
    Ok(Uuid::parse_str(created["id"].as_str().ok_or("set id")?)?)
}

fn personal_entry_id(options: &Value, set_id: Uuid) -> Option<String> {
    let set_token = set_id.to_string();
    options["protocols"]
        .as_array()?
        .iter()
        .flat_map(|protocol| protocol["accounts"].as_array().into_iter().flatten())
        .find(|account| {
            account["kind"].as_str() == Some("personal")
                && account["entry_id"]
                    .as_str()
                    .is_some_and(|value| value.contains(&set_token))
        })
        .and_then(|account| account["entry_id"].as_str())
        .map(str::to_string)
}

async fn seed_local_connection_target(
    pool: &PgPool,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (target_id, _) = seed_device(pool, "pip637-materialize").await?;
    let ip_id = Uuid::now_v7();
    let interface_id = Uuid::now_v7();
    sqlx::query("INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, description, comments) VALUES ($1, '{}', '127.0.0.1/32', 'active', '', '', '')")
        .bind(ip_id)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO dcim_interface (id, custom_field_data, device_id, name, _name, label, description, type, enabled, mgmt_only, mark_connected) VALUES ($1, '{}', $2, 'pip637-materialize', 'pip637-materialize', '', '', 'virtual', true, false, false)")
        .bind(interface_id)
        .bind(target_id)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE ipam_ipaddress SET assigned_object_id = $2, assigned_object_type_id = (SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface') WHERE id = $1")
        .bind(ip_id)
        .bind(interface_id)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET primary_ip4_id = $2 WHERE id = $1")
        .bind(target_id)
        .bind(ip_id)
        .execute(pool)
        .await?;
    Ok(target_id)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn user_auth_password_is_refused_on_the_generic_surface()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let admin = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    // The refusal runs before any consumer lookup, so an unused id proves that
    // neither a binding nor a consumption record can appear.
    let user_id = Uuid::now_v7();

    let payload = apply_payload(
        "user_auth_password",
        user_id,
        "user",
        user_id,
        "local_password",
    );
    let (status, body) =
        request_status(&app, "PUT", "/api/v1/secret-fields", Some(&payload), &admin).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = String::from_utf8_lossy(&body);
    assert!(
        message.contains("/api/v1/user/settings/password"),
        "the refusal must name the canonical password endpoint; got: {message}"
    );
    assert_eq!(
        binding_count(&state.db_pool, "user_auth_password", user_id).await?,
        0,
        "a refused password write must not create a credential-plane binding"
    );

    let (status, _) = request_status(
        &app,
        "GET",
        &format!("/api/v1/secret-fields?consumer_type=user_auth_password&consumer_id={user_id}"),
        None,
        &admin,
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assistant_instance_requires_settings_assistant_and_secret_authority()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let user = create_restricted_user(&app, &state.db_pool, "assistant").await?;
    let consumer_id = Uuid::parse_str(ASSISTANT_INSTANCE_ID)?;
    grant(&state.db_pool, user.id, "UPDATE", "SECRET_VARIABLE", &["*"]).await?;

    let payload = apply_payload(
        "assistant_instance",
        consumer_id,
        "instance",
        consumer_id,
        "api_key",
    );
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a secret-variable grant alone must not write the assistant key"
    );
    assert_eq!(
        binding_count(&state.db_pool, "assistant_instance", consumer_id).await?,
        0,
        "the denied write must not create a binding"
    );

    let get_uri =
        format!("/api/v1/secret-fields?consumer_type=assistant_instance&consumer_id={consumer_id}");
    let (status, _) = request_status(&app, "GET", &get_uri, None, &user.cookie).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "presence needs the settings and assistant owners, not a secret grant"
    );

    grant(&state.db_pool, user.id, "READ", "SETTINGS", &["*"]).await?;
    grant(&state.db_pool, user.id, "READ", "ASSISTANT", &["*"]).await?;
    let (status, body) = request_status(&app, "GET", &get_uri, None, &user.cookie).await?;
    assert_eq!(status, StatusCode::OK, "owner reads expose presence only");
    let states: Value = serde_json::from_slice(&body)?;
    assert_eq!(states.as_array().map(Vec::len), Some(0));

    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "presence reads do not grant the write"
    );

    grant(&state.db_pool, user.id, "UPDATE", "SETTINGS", &["*"]).await?;
    grant(&state.db_pool, user.id, "UPDATE", "ASSISTANT", &["*"]).await?;
    let (status, body) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "settings, assistant and secret mutation together own the key"
    );
    let written: Value = serde_json::from_slice(&body)?;
    assert_eq!(written["has_value"].as_bool(), Some(true));
    assert_eq!(
        binding_count(&state.db_pool, "assistant_instance", consumer_id).await?,
        1
    );

    // The assistant instance is a singleton in a shared integration database;
    // clear the field through the same authority so later suites see it unset.
    let clear_payload = json!({
        "consumer_type": "assistant_instance",
        "consumer_id": consumer_id,
        "owner_scope_type": "instance",
        "owner_scope_id": consumer_id,
        "field_key": "api_key",
        "intent": "clear",
        "value": null,
    })
    .to_string();
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&clear_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        binding_count(&state.db_pool, "assistant_instance", consumer_id).await?,
        0
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn proxy_node_secret_write_requires_proxy_and_secret_authority()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let secret_only = create_restricted_user(&app, &state.db_pool, "proxy-secret").await?;
    let owner_only = create_restricted_user(&app, &state.db_pool, "proxy-owner").await?;
    let both = create_restricted_user(&app, &state.db_pool, "proxy-both").await?;
    let node_id = Uuid::now_v7();
    seed_native_proxy_node(&state.db_pool, node_id).await;
    grant(
        &state.db_pool,
        secret_only.id,
        "SECRET",
        "SECRET_VARIABLE",
        &["*"],
    )
    .await?;
    grant(&state.db_pool, both.id, "UPDATE", "PROXY_NODE", &["*"]).await?;
    grant(&state.db_pool, both.id, "SECRET", "SECRET_VARIABLE", &["*"]).await?;
    grant(
        &state.db_pool,
        owner_only.id,
        "UPDATE",
        "PROXY_NODE",
        &["*"],
    )
    .await?;

    let payload = apply_payload(
        "proxy_node:credential",
        node_id,
        "proxy_node",
        node_id,
        "node_secret",
    );
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &secret_only.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        binding_count(&state.db_pool, "proxy_node:credential", node_id).await?,
        0
    );
    for intent in ["rotate", "clear"] {
        let mut mutation: Value = serde_json::from_str(&payload)?;
        mutation["intent"] = json!(intent);
        let (status, _) = request_status(
            &app,
            "PUT",
            "/api/v1/secret-fields",
            Some(&mutation.to_string()),
            &owner_only.cookie,
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN, "proxy-only {intent}");
        assert_eq!(
            binding_count(&state.db_pool, "proxy_node:credential", node_id).await?,
            0
        );
    }

    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &owner_only.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        binding_count(&state.db_pool, "proxy_node:credential", node_id).await?,
        0
    );
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &both.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        binding_count(&state.db_pool, "proxy_node:credential", node_id).await?,
        1
    );
    let mut clear: Value = serde_json::from_str(&payload)?;
    clear["intent"] = json!("clear");
    clear["value"] = Value::Null;
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&clear.to_string()),
        &owner_only.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        binding_count(&state.db_pool, "proxy_node:credential", node_id).await?,
        1,
        "destination-only authority cannot clear an issued proxy credential"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn sync_provider_secret_write_requires_inventory_and_secret_update()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let secret_only = create_restricted_user(&app, &state.db_pool, "provider-secret").await?;
    let owner_only = create_restricted_user(&app, &state.db_pool, "provider-owner").await?;
    let both = create_restricted_user(&app, &state.db_pool, "provider-both").await?;
    let provider_id = Uuid::now_v7();
    SqlxProviderRepository::new(state.db_pool.clone())
        .create(Provider {
            id: provider_id,
            domain_id: provider_id,
            name: format!("pip637-provider-{provider_id}"),
            provider_type: ProviderType::Netbox,
            config: json!({}),
            is_enabled: true,
        })
        .await?;
    grant(
        &state.db_pool,
        secret_only.id,
        "UPDATE",
        "SECRET_VARIABLE",
        &["*"],
    )
    .await?;
    grant(&state.db_pool, owner_only.id, "UPDATE", "INVENTORY", &["*"]).await?;
    grant(&state.db_pool, both.id, "UPDATE", "INVENTORY", &["*"]).await?;
    grant(&state.db_pool, both.id, "UPDATE", "SECRET_VARIABLE", &["*"]).await?;

    let payload = apply_payload(
        "sync_provider",
        provider_id,
        "provider",
        provider_id,
        "api_token",
    );
    for (user, label) in [
        (&secret_only, "a secret mutation alone"),
        (&owner_only, "inventory update alone"),
    ] {
        let (status, _) = request_status(
            &app,
            "PUT",
            "/api/v1/secret-fields",
            Some(&payload),
            &user.cookie,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{label} must not rewrite a provider credential"
        );
        assert_eq!(
            binding_count(&state.db_pool, "sync_provider", provider_id).await?,
            0
        );
    }

    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &both.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "provider update plus secret mutation is the canonical write path"
    );
    assert_eq!(
        binding_count(&state.db_pool, "sync_provider", provider_id).await?,
        1
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connection_config_secret_write_requires_config_context_update()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let secret_only = create_restricted_user(&app, &state.db_pool, "connconf-secret").await?;
    let owner_only = create_restricted_user(&app, &state.db_pool, "connconf-owner").await?;
    let record_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connconf_record (id, name, protocol, params) VALUES ($1, $2, 'ssh', '{}'::jsonb)",
    )
    .bind(record_id)
    .bind(format!("pip637-record-{record_id}"))
    .execute(&state.db_pool)
    .await?;
    grant(
        &state.db_pool,
        secret_only.id,
        "UPDATE",
        "SECRET_VARIABLE",
        &["*"],
    )
    .await?;
    grant(
        &state.db_pool,
        owner_only.id,
        "UPDATE",
        "CONFIG_CONTEXT",
        &["*"],
    )
    .await?;

    let payload = apply_payload(
        "connection_config:record",
        record_id,
        "connection_config",
        record_id,
        "password",
    );
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &secret_only.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        binding_count(&state.db_pool, "connection_config:record", record_id).await?,
        0
    );

    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &owner_only.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "connection-config records are owned by config-context update"
    );
    assert_eq!(
        binding_count(&state.db_pool, "connection_config:record", record_id).await?,
        1
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn remaining_domain_consumers_reject_a_secret_variable_grant()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let user = create_restricted_user(&app, &state.db_pool, "domains").await?;
    grant(&state.db_pool, user.id, "UPDATE", "SECRET_VARIABLE", &["*"]).await?;

    for (consumer_type, consumer_id, owner_scope_type, field_key) in [
        ("oidc_settings", Uuid::now_v7(), "system", "client_secret"),
        (
            "service_principal:credential",
            Uuid::now_v7(),
            "service_principal",
            "ssh_key",
        ),
        (
            "connection_scope:connection_target",
            Uuid::now_v7(),
            "connection_target",
            "piping.connections.ssh.0.password",
        ),
        (
            "inventory_custom_field",
            Uuid::now_v7(),
            "inventory_custom_field",
            "pip637_field",
        ),
    ] {
        let payload = apply_payload(
            consumer_type,
            consumer_id,
            owner_scope_type,
            consumer_id,
            field_key,
        );
        let (status, _) = request_status(
            &app,
            "PUT",
            "/api/v1/secret-fields",
            Some(&payload),
            &user.cookie,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{consumer_type} must not accept a generic secret grant"
        );
        assert_eq!(
            binding_count(&state.db_pool, consumer_type, consumer_id).await?,
            0,
            "{consumer_type} must not create a binding on denial"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn playbook_principal_grant_cannot_manage_source_credentials()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = &state.db_pool;
    let user = create_restricted_user(&app, pool, "playbook-principals").await?;
    grant(pool, user.id, "READ", "SERVICE_PRINCIPAL", &["*"]).await?;
    grant(pool, user.id, "UPDATE", "SERVICE_PRINCIPAL", &["*"]).await?;
    let domain = Uuid::now_v7();
    let providers = SqlxProviderRepository::new(pool.clone());
    providers
        .create(Provider {
            id: domain,
            domain_id: domain,
            name: format!("domain-{domain}"),
            provider_type: ProviderType::Netbox,
            config: json!({"sync_mode":"pull_only"}),
            is_enabled: true,
        })
        .await?;
    let source = providers
        .domain_principal(domain, domain, Some(true))
        .await?
        .ok_or("source principal")?;
    let playbook: Uuid = sqlx::query_scalar(
        "INSERT INTO service_principal (name,slug,kind) VALUES ($1,$1,'playbook') RETURNING id",
    )
    .bind(format!("playbook-{}", Uuid::now_v7()))
    .fetch_one(pool)
    .await?;
    let field_type = "service_principal:credential";
    for (principal, expected, count) in [
        (playbook, StatusCode::OK, 1),
        (source, StatusCode::NOT_FOUND, 0),
    ] {
        let payload = apply_payload(
            field_type,
            principal,
            "service_principal",
            principal,
            "ssh_key",
        );
        let (status, _) = request_status(
            &app,
            "PUT",
            "/api/v1/secret-fields",
            Some(&payload),
            &user.cookie,
        )
        .await?;
        assert_eq!(status, expected);
        let path =
            format!("/api/v1/secret-fields?consumer_type={field_type}&consumer_id={principal}");
        let (status, _) = request_status(&app, "GET", &path, None, &user.cookie).await?;
        assert_eq!(status, expected);
        assert_eq!(binding_count(pool, field_type, principal).await?, count);
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn binding_a_named_secret_requires_secret_authority_on_that_secret()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let user = create_restricted_user(&app, &state.db_pool, "named-secret").await?;
    let record_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connconf_record (id, name, protocol, params) VALUES ($1, $2, 'ssh', '{}'::jsonb)",
    )
    .bind(record_id)
    .bind(format!("pip637-named-secret-{record_id}"))
    .execute(&state.db_pool)
    .await?;
    grant(&state.db_pool, user.id, "UPDATE", "CONFIG_CONTEXT", &["*"]).await?;

    let secret_id = Uuid::now_v7();
    sqlx::query("INSERT INTO secrets_variable (id, key, kind) VALUES ($1, $2, 'named')")
        .bind(secret_id)
        .bind(format!("pip637/named/{secret_id}"))
        .execute(&state.db_pool)
        .await?;

    let payload = json!({
        "consumer_type": "connection_config:record",
        "consumer_id": record_id,
        "owner_scope_type": "connection_config",
        "owner_scope_id": record_id,
        "field_key": "password",
        "intent": "set",
        "secret_id": secret_id,
    })
    .to_string();
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the config-context owner grant must not borrow an unrevealable named secret"
    );
    assert_eq!(
        binding_count(&state.db_pool, "connection_config:record", record_id).await?,
        0,
        "the denied rebind must not create a binding"
    );

    let resource = format!("secret_variable:{secret_id}");
    grant(
        &state.db_pool,
        user.id,
        "SECRET",
        "SECRET_VARIABLE",
        &[resource.as_str()],
    )
    .await?;
    let (status, body) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a per-secret Secret grant allows binding that named secret"
    );
    let written: Value = serde_json::from_slice(&body)?;
    let expected_secret = secret_id.to_string();
    assert_eq!(
        written["secret_id"].as_str(),
        Some(expected_secret.as_str())
    );
    let bound: Uuid = sqlx::query_scalar(
        "SELECT secret_id FROM secret_usage_binding WHERE consumer_type = $1 AND consumer_id = $2",
    )
    .bind("connection_config:record")
    .bind(record_id)
    .fetch_one(&state.db_pool)
    .await?;
    assert_eq!(bound, secret_id);

    // Clear the demo binding and remove the synthetic named secret so other
    // suites listing named secrets see no extra row.
    let clear_payload = json!({
        "consumer_type": "connection_config:record",
        "consumer_id": record_id,
        "owner_scope_type": "connection_config",
        "owner_scope_id": record_id,
        "field_key": "password",
        "intent": "clear",
        "value": null,
    })
    .to_string();
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&clear_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    sqlx::query("DELETE FROM secrets_variable WHERE id = $1")
        .bind(secret_id)
        .execute(&state.db_pool)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn personal_credentials_are_owner_session_only()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let user = create_restricted_user(&app, &state.db_pool, "account-plane").await?;
    grant(&state.db_pool, user.id, "READ", "CONNECTION_TARGET", &["*"]).await?;
    grant(
        &state.db_pool,
        user.id,
        "CONNECT",
        "CONNECTION_TARGET",
        &["*"],
    )
    .await?;

    let set_id = create_personal_set(&app, &user.cookie, "rdp", "own").await?;
    let payload = apply_payload(
        "user_connection_credential_set",
        set_id,
        "user",
        user.id,
        "rdp_password",
    );
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an owner session writes an inline own credential without a secret scope"
    );

    let get_uri = format!(
        "/api/v1/secret-fields?consumer_type=user_connection_credential_set&consumer_id={set_id}"
    );
    let (status, body) = request_status(&app, "GET", &get_uri, None, &user.cookie).await?;
    assert_eq!(status, StatusCode::OK);
    let states: Value = serde_json::from_slice(&body)?;
    assert!(
        states.as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["has_value"].as_bool() == Some(true))),
        "the owner session reads presence without a secret scope"
    );

    // A second user's set is not reachable even with the payload owner scope
    // pointed at the actor.
    let foreign_user = Uuid::now_v7();
    let foreign_set = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(foreign_user)
    .bind(format!("pip637-foreign-{foreign_user}"))
    .bind(format!("pip637-foreign-{foreign_user}@test.local"))
    .execute(&state.db_pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO connections_user_credential_set (id, user_id, protocol, name, is_default, params) VALUES ($1, $2, 'rdp', $3, false, '{"credentials":{"username":"operator"}}'::jsonb)"#,
    )
    .bind(foreign_set)
    .bind(foreign_user)
    .bind(format!("foreign-{foreign_set}"))
    .execute(&state.db_pool)
    .await?;
    let foreign_payload = apply_payload(
        "user_connection_credential_set",
        foreign_set,
        "user",
        user.id,
        "rdp_password",
    );
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&foreign_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the owner session cannot write another user's set"
    );
    assert_eq!(
        binding_count(
            &state.db_pool,
            "user_connection_credential_set",
            foreign_set
        )
        .await?,
        0,
        "the foreign-set denial must not create a binding"
    );

    // A named/shared secret reference is outside the personal account contract.
    let named_secret = Uuid::now_v7();
    sqlx::query("INSERT INTO secrets_variable (id, key, kind) VALUES ($1, $2, 'named')")
        .bind(named_secret)
        .bind(format!("pip637/shared/{named_secret}"))
        .execute(&state.db_pool)
        .await?;
    let named_payload = json!({
        "consumer_type": "user_connection_credential_set",
        "consumer_id": set_id,
        "owner_scope_type": "user",
        "owner_scope_id": user.id,
        "field_key": "rdp_password",
        "intent": "set",
        "secret_id": named_secret,
    })
    .to_string();
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&named_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "personal fields reject a named secret reference"
    );
    assert_eq!(
        binding_count(&state.db_pool, "user_connection_credential_set", set_id).await?,
        1,
        "the rejected named reference must not add or replace the field binding"
    );
    sqlx::query("DELETE FROM secrets_variable WHERE id = $1")
        .bind(named_secret)
        .execute(&state.db_pool)
        .await?;

    // Network credentials cannot enter the account plane even with broad scopes.
    let issued = state
        .services
        .user_api_tokens
        .create_for_user(
            user.id,
            CreateUserApiTokenInput {
                name: "pip637 account-plane token".into(),
                scopes: vec![
                    UserApiTokenScope {
                        action: Action::Secret,
                        resource_type: ResourceType::SecretVariable,
                        resource_pattern: "*".into(),
                    },
                    UserApiTokenScope {
                        action: Action::Connect,
                        resource_type: ResourceType::ConnectionTarget,
                        resource_pattern: "*".into(),
                    },
                ],
                expires_in_seconds: Some(3600),
            },
            chrono::Utc::now(),
        )
        .await?;
    let (status, body) = request_with_auth(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        None,
        Some(&issued.raw_token),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a PAT must not write the personal account plane"
    );
    assert!(
        String::from_utf8_lossy(&body).contains("ACCOUNT_SESSION_REQUIRED"),
        "the refusal must name the account-session contract"
    );
    let (status, _) =
        request_with_auth(&app, "GET", &get_uri, None, None, Some(&issued.raw_token)).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a PAT must not read personal credential presence"
    );
    assert_eq!(
        binding_count(&state.db_pool, "user_connection_credential_set", set_id).await?,
        1,
        "the denied PAT calls must not change the binding"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn owner_field_secret_materializes_without_a_secret_scope()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let state = build_test_app_state_with(|settings| {
        settings.server.bind = address.to_string();
        settings.auth.local_enabled = true;
    })
    .await?;
    let target_id = seed_local_connection_target(&state.db_pool).await?;
    let app = piping_backend::app::build_router(state.clone());
    let served_app = app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, served_app).await });

    // Launch options only list personal sets after at least one shared account
    // exists for the protocol; seed an RDP record assigned to this target.
    let record_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connconf_record (id, name, protocol, params) VALUES ($1, $2, 'rdp', '{\"host\":\"127.0.0.1\",\"port\":3389,\"credentials\":{\"username\":\"shared\"}}'::jsonb)",
    )
    .bind(record_id)
    .bind(format!("pip637-shared-{record_id}"))
    .execute(&state.db_pool)
    .await?;
    sqlx::query(
        "INSERT INTO connconf_assignment (id, record_id, scope_type, scope_id) VALUES ($1, $2, 'device', $3)",
    )
    .bind(Uuid::now_v7())
    .bind(record_id)
    .bind(target_id)
    .execute(&state.db_pool)
    .await?;

    let user = create_restricted_user(&app, &state.db_pool, "materialize").await?;
    grant(&state.db_pool, user.id, "READ", "CONNECTION_TARGET", &["*"]).await?;
    grant(
        &state.db_pool,
        user.id,
        "CONNECT",
        "CONNECTION_TARGET",
        &["*"],
    )
    .await?;

    let set_id = create_personal_set(&app, &user.cookie, "rdp", "materialize").await?;
    let password = "pip637-own-rdp-password";
    let payload = json!({
        "consumer_type": "user_connection_credential_set",
        "consumer_id": set_id,
        "owner_scope_type": "user",
        "owner_scope_id": user.id,
        "field_key": "rdp_password",
        "intent": "set",
        "value": password,
    })
    .to_string();
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = request_status(
        &app,
        "GET",
        &format!("/api/v1/connections/targets/{target_id}/launch-options"),
        None,
        &user.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let options: Value = serde_json::from_slice(&body)?;
    let entry_id = personal_entry_id(&options, set_id).ok_or("personal launch entry")?;

    let session_payload = json!({
        "target_id": target_id,
        "protocol": "rdp",
        "metadata": {"entryId": entry_id},
    })
    .to_string();
    let (status, body) = request_status(
        &app,
        "POST",
        "/api/v1/connections/sessions",
        Some(&session_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "owner field credential launch: {}",
        String::from_utf8_lossy(&body)
    );
    let session: Value = serde_json::from_slice(&body)?;
    let session_id = session["session"]["id"].as_str().ok_or("session id")?;

    // An old/shared named binding on a selected set must not inherit the owner
    // exemption: it would otherwise follow the named secret's rotation.
    let borrowed_set = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connections_user_credential_set (id, user_id, protocol, name, is_default) VALUES ($1, $2, 'rdp', $3, false)",
    )
    .bind(borrowed_set)
    .bind(user.id)
    .bind(format!("pip637-borrowed-{borrowed_set}"))
    .execute(&state.db_pool)
    .await?;
    let named_secret = Uuid::now_v7();
    sqlx::query("INSERT INTO secrets_variable (id, key, kind) VALUES ($1, $2, 'named')")
        .bind(named_secret)
        .bind(format!("pip637/borrowed/{named_secret}"))
        .execute(&state.db_pool)
        .await?;
    sqlx::query(
        "INSERT INTO secret_usage_binding (consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) VALUES ('user_connection_credential_set', $1, 'rdp_password', 'user', $2, $3)",
    )
    .bind(borrowed_set)
    .bind(user.id)
    .bind(named_secret)
    .execute(&state.db_pool)
    .await?;
    let rebind_payload = json!({
        "consumer_type": "user_connection_credential_set",
        "consumer_id": borrowed_set,
        "owner_scope_type": "user",
        "owner_scope_id": user.id,
        "field_key": "rdp_password",
        "intent": "set",
        "secret_id": named_secret,
    })
    .to_string();
    let (status, _) = request_status(
        &app,
        "PUT",
        "/api/v1/secret-fields",
        Some(&rebind_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an older named binding cannot be re-selected through the account plane"
    );
    let (status, body) = request_status(
        &app,
        "GET",
        &format!("/api/v1/connections/targets/{target_id}/launch-options"),
        None,
        &user.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let options: Value = serde_json::from_slice(&body)?;
    let borrowed_entry =
        personal_entry_id(&options, borrowed_set).ok_or("borrowed launch entry")?;
    let borrowed_payload = json!({
        "target_id": target_id,
        "protocol": "rdp",
        "metadata": {"entryId": borrowed_entry},
    })
    .to_string();
    let (status, body) = request_status(
        &app,
        "POST",
        "/api/v1/connections/sessions",
        Some(&borrowed_payload),
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a named binding on the selected set must not borrow the owner exemption; body: {}",
        String::from_utf8_lossy(&body)
    );

    // The positive session was created with only Connect; reading the materialized
    // credential additionally needs the target-scoped Secret leg, never a global
    // secret-variable grant.
    grant(
        &state.db_pool,
        user.id,
        "SECRET",
        "CONNECTION_TARGET",
        &["*"],
    )
    .await?;
    let (status, body) = request_status(
        &app,
        "GET",
        &format!("/api/v1/connections/sessions/{session_id}/client-credentials"),
        None,
        &user.cookie,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the owner field secret must materialize without a secret scope"
    );
    let credentials: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        credentials["credentials"]["password"].as_str(),
        Some(password)
    );

    sqlx::query("DELETE FROM secret_usage_binding WHERE consumer_id = $1")
        .bind(borrowed_set)
        .execute(&state.db_pool)
        .await?;
    sqlx::query("DELETE FROM secrets_variable WHERE id = $1")
        .bind(named_secret)
        .execute(&state.db_pool)
        .await?;
    server.abort();
    let _ = server.await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn source_principal_read_requires_source_and_exact_principal_grants()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = &state.db_pool;
    let providers = SqlxProviderRepository::new(pool.clone());
    let mut sources = Vec::new();
    for label in ["owned", "foreign"] {
        let id = Uuid::now_v7();
        let provider = providers
            .create(Provider {
                id,
                domain_id: id,
                name: format!("pip756-source-{label}-{id}"),
                provider_type: ProviderType::Netbox,
                config: json!({"sync_mode": "pull_only"}),
                is_enabled: true,
            })
            .await?;
        let principal = providers
            .domain_principal(provider.id, provider.domain_id, Some(true))
            .await?
            .ok_or("source principal")?;
        sources.push((provider.id, provider.domain_id, principal));
    }
    let (owned_id, owned_domain, owned_principal) = sources[0];
    let (foreign_id, foreign_domain, foreign_principal) = sources[1];

    let playbook_only = create_restricted_user(&app, pool, "source-playbook-only").await?;
    let source_only = create_restricted_user(&app, pool, "source-inventory-only").await?;
    let owned_reader = create_restricted_user(&app, pool, "source-owned").await?;
    let foreign_reader = create_restricted_user(&app, pool, "source-foreign").await?;

    // The pre-0069 playbook-principal grant: a whole-type ServicePrincipal read
    // with no live permission on a source behind it.
    grant(pool, playbook_only.id, "READ", "SERVICE_PRINCIPAL", &["*"]).await?;
    let owned_source = format!("inventory:source:{owned_id}");
    let owned_row = format!("service_principal:{owned_principal}");
    let foreign_source = format!("inventory:source:{foreign_id}");
    let foreign_row = format!("service_principal:{foreign_principal}");
    grant(
        pool,
        source_only.id,
        "READ",
        "INVENTORY",
        &[owned_source.as_str()],
    )
    .await?;
    grant(
        pool,
        owned_reader.id,
        "READ",
        "INVENTORY",
        &[owned_source.as_str()],
    )
    .await?;
    grant(
        pool,
        owned_reader.id,
        "READ",
        "SERVICE_PRINCIPAL",
        &[owned_row.as_str()],
    )
    .await?;
    grant(
        pool,
        foreign_reader.id,
        "READ",
        "INVENTORY",
        &[foreign_source.as_str()],
    )
    .await?;
    grant(
        pool,
        foreign_reader.id,
        "READ",
        "SERVICE_PRINCIPAL",
        &[foreign_row.as_str()],
    )
    .await?;

    let owned_uri = format!("/api/v1/providers/{owned_id}/service-principal");
    let foreign_uri = format!("/api/v1/providers/{foreign_id}/service-principal");
    for (user, label) in [
        (&playbook_only, "a playbook-principal grant"),
        (&source_only, "the source grant alone"),
    ] {
        let (status, _) = request_status(&app, "GET", &owned_uri, None, &user.cookie).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{label} must not read a source principal"
        );
    }

    let (status, body) =
        request_status(&app, "GET", &owned_uri, None, &owned_reader.cookie).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "body: {}",
        String::from_utf8_lossy(&body)
    );
    let principal: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        principal,
        json!({
            "service_principal_id": owned_principal,
            "domain_id": owned_domain,
            "status": "active",
            "can_update": false,
        }),
        "the response is identity and liveness only"
    );

    let (status, _) = request_status(&app, "GET", &foreign_uri, None, &owned_reader.cookie).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a grant on one source must not reach another source"
    );

    let (status, body) =
        request_status(&app, "GET", &foreign_uri, None, &foreign_reader.cookie).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "body: {}",
        String::from_utf8_lossy(&body)
    );
    let principal: Value = serde_json::from_slice(&body)?;
    assert_eq!(principal["service_principal_id"], json!(foreign_principal));
    assert_eq!(principal["domain_id"], json!(foreign_domain));

    sqlx::query("UPDATE sync_provider SET is_enabled = false WHERE id = $1")
        .bind(owned_id)
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE service_principal SET status = 'revoked', revoked_at = now() WHERE id = $1",
    )
    .bind(owned_principal)
    .execute(pool)
    .await?;
    let (status, body) =
        request_status(&app, "GET", &owned_uri, None, &owned_reader.cookie).await?;
    assert_eq!(status, StatusCode::OK);
    let principal: Value = serde_json::from_slice(&body)?;
    assert_eq!(principal["status"], json!("revoked"));

    // ServicePrincipal is not a token-grantable resource.
    let issued = state
        .services
        .user_api_tokens
        .create_for_user(
            owned_reader.id,
            CreateUserApiTokenInput {
                name: "pip756 source principal token".into(),
                scopes: vec![UserApiTokenScope {
                    action: Action::Read,
                    resource_type: ResourceType::Inventory,
                    resource_pattern: owned_source.clone(),
                }],
                expires_in_seconds: Some(3600),
            },
            chrono::Utc::now(),
        )
        .await?;
    let (status, body) =
        request_with_auth(&app, "GET", &owned_uri, None, None, Some(&issued.raw_token)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        String::from_utf8_lossy(&body).contains("TOKEN_SCOPE_DENIED"),
        "the token ceiling, not an RBAC decision, must refuse the second guard: {}",
        String::from_utf8_lossy(&body)
    );

    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn source_principal_lifecycle_requires_both_scopes_and_revocation_is_terminal()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = &state.db_pool;
    let providers = SqlxProviderRepository::new(pool.clone());
    let id = Uuid::now_v7();
    providers
        .create(Provider {
            id,
            domain_id: id,
            name: format!("pip756-lifecycle-{id}"),
            provider_type: ProviderType::Netbox,
            config: json!({"sync_mode": "pull_only"}),
            is_enabled: false,
        })
        .await?;
    let principal = providers
        .domain_principal(id, id, None)
        .await?
        .ok_or("source principal")?;
    let source_scope = format!("inventory:source:{id}");
    let principal_scope = format!("service_principal:{principal}");
    let user = create_restricted_user(&app, pool, "source-lifecycle").await?;
    let uri = format!("/api/v1/providers/{id}/service-principal");
    grant(pool, user.id, "READ", "INVENTORY", &[&source_scope]).await?;
    grant(
        pool,
        user.id,
        "READ",
        "SERVICE_PRINCIPAL",
        &[&principal_scope],
    )
    .await?;
    grant(pool, user.id, "UPDATE", "INVENTORY", &[&source_scope]).await?;
    let (status, body) = request_status(&app, "GET", &uri, None, &user.cookie).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&body)?["can_update"], false);
    let (status, _) = request_status(
        &app,
        "PATCH",
        &uri,
        Some(r#"{"status":"disabled"}"#),
        &user.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    grant(
        pool,
        user.id,
        "UPDATE",
        "SERVICE_PRINCIPAL",
        &[&principal_scope],
    )
    .await?;
    let token = state
        .services
        .user_api_tokens
        .create_for_user(
            user.id,
            CreateUserApiTokenInput {
                name: "pip756 lifecycle ceiling".into(),
                scopes: vec![UserApiTokenScope {
                    action: Action::Update,
                    resource_type: ResourceType::Inventory,
                    resource_pattern: source_scope,
                }],
                expires_in_seconds: Some(3600),
            },
            chrono::Utc::now(),
        )
        .await?;
    let (status, _) = request_with_auth(
        &app,
        "PATCH",
        &uri,
        Some(r#"{"status":"disabled"}"#),
        None,
        Some(&token.raw_token),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request_status(
        &app,
        "PATCH",
        &uri,
        Some(r#"{"status":"disabled","domain_id":"ignored"}"#),
        &user.cookie,
    )
    .await?;
    assert!(status.is_client_error());
    let initial_status: String =
        sqlx::query_scalar("SELECT status FROM service_principal WHERE id = $1")
            .bind(principal)
            .fetch_one(pool)
            .await?;
    assert_eq!(initial_status, "active");
    for desired in ["disabled", "active", "revoked"] {
        let body = json!({"status": desired}).to_string();
        let (status, body) = request_status(&app, "PATCH", &uri, Some(&body), &user.cookie).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let response: Value = serde_json::from_slice(&body)?;
        assert_eq!(response["service_principal_id"], json!(principal));
        assert_eq!(response["domain_id"], json!(id));
        assert_eq!(response["status"], json!(desired));
        let (status, body) = request_status(&app, "GET", &uri, None, &user.cookie).await?;
        assert_eq!(status, StatusCode::OK);
        let current: Value = serde_json::from_slice(&body)?;
        assert_eq!(current, response);
        assert_eq!(current["can_update"], desired != "revoked");
    }
    let revoked_at: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT revoked_at FROM service_principal WHERE id = $1")
            .bind(principal)
            .fetch_one(pool)
            .await?;
    assert!(revoked_at.is_some());
    for desired in ["active", "disabled"] {
        let body = json!({"status": desired}).to_string();
        let (status, _) = request_status(&app, "PATCH", &uri, Some(&body), &user.cookie).await?;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let persisted: (String, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT status, revoked_at FROM service_principal WHERE id = $1")
            .bind(principal)
            .fetch_one(pool)
            .await?;
    assert_eq!(persisted, ("revoked".to_string(), revoked_at));
    Ok(())
}
