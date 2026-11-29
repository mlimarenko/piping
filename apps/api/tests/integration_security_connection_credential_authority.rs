//! PIP-637: stored connection credentials need their own target-scoped authority.
//!
//! The reported chain: a Connect-only actor that can also rewrite inventory can
//! move a target's address or pick an unbound port, and the server would then
//! send the saved password/private key to the new endpoint. These tests drive the
//! real connection service and the real policy engine against PostgreSQL — no
//! proxy, no network — and prove that stored credentials are exported only under
//! an authority minted for the concrete target, while caller-inline credentials
//! and the existing scheduled delegation keep working.
mod common;

use piping_backend::contexts::connections::application::{
    ResolveSshExecutionLaunchInput, StoredCredentialDelegation,
};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::secrets::application::SecretStore;
use piping_inventory_domain::shared::request_context::{RequestAuth, RequestContext};
use serde_json::{Map, Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SHARED_KEY_MARKER: &str = "synthetic-shared-private-key";

/// Device target whose only interface is `address`: the attacker-chosen endpoint
/// the actor reaches after rewriting inventory. The address IS bound, so only the
/// credential gate stands between the actor and the stored key.
async fn seed_bound_target(pool: &sqlx::PgPool, address: &str) -> TestResult<Uuid> {
    let (target_id, _) = common::seed_device(pool, "credential-authority").await?;
    let ip_id = Uuid::now_v7();
    let interface_id = Uuid::now_v7();
    sqlx::query("INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, description, comments) VALUES ($1, '{}', $2::inet, 'active', '', '', '')")
        .bind(ip_id)
        .bind(address)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO dcim_interface (id, custom_field_data, device_id, name, _name, label, description, type, enabled, mgmt_only, mark_connected) VALUES ($1, '{}', $2, 'ssh-authz', 'ssh-authz', '', '', 'virtual', true, false, false)")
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

/// SSH connection-config record assigned at device scope. `shared_key` binds a
/// stored private key to `credentials.private_key`; `None` leaves the record
/// credential-free so a caller-supplied inline password is the only credential.
async fn seed_ssh_record(
    pool: &sqlx::PgPool,
    target_id: Uuid,
    host: &str,
    port: u16,
    shared_key: Option<Uuid>,
) -> TestResult<Uuid> {
    let record_id = Uuid::now_v7();
    let params = match shared_key {
        Some(key) => json!({
            "host": host,
            "port": port,
            "credentials": { "username": "ops", "private_key": key.to_string() }
        }),
        None => json!({
            "host": host,
            "port": port,
            "credentials": { "username": "ops" }
        }),
    };
    sqlx::query("INSERT INTO connconf_record (id, name, description, protocol, base_record_id, enabled, params) VALUES ($1,$2,'','ssh',NULL,true,$3)")
        .bind(record_id)
        .bind(format!("credential-authority-{}", common::unique_suffix()))
        .bind(params)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO connconf_assignment (id, record_id, scope_type, scope_id, enabled) VALUES ($1,$2,'device',$3,true)")
        .bind(Uuid::now_v7())
        .bind(record_id)
        .bind(target_id)
        .execute(pool)
        .await?;
    if let Some(key) = shared_key {
        sqlx::query("INSERT INTO secrets_variable (id, key, is_masked, is_protected, kind, description, retire_with_field_usage) VALUES ($1,$2,true,false,'field','',false)")
            .bind(key)
            .bind(format!("credential-authority-{key}"))
            .execute(pool)
            .await?;
        sqlx::query("INSERT INTO secret_usage_binding (consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) VALUES ('connection_config:record',$1,'credentials.private_key','connection_config',$1,$2)")
            .bind(record_id)
            .bind(key)
            .execute(pool)
            .await?;
    }
    Ok(record_id)
}

async fn seed_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let user_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,auth_source) VALUES ($1,$2,$3,'local')",
    )
    .bind(user_id)
    .bind(format!("{prefix}-{}", common::unique_suffix()))
    .bind(format!("{user_id}@example.invalid"))
    .execute(pool)
    .await?;
    Ok(user_id)
}

async fn grant(
    pool: &sqlx::PgPool,
    user_id: Uuid,
    name: &str,
    actions: Value,
    resource_types: Value,
    resources: Value,
) -> TestResult {
    sqlx::query("INSERT INTO rbac_policy (id,name,effect,actions,resource_types,subjects,resources,enabled) VALUES ($1,$2,'allow',$3,$4,$5,$6,true)")
        .bind(Uuid::now_v7())
        .bind(format!("credential-authority-{name}-{}", common::unique_suffix()))
        .bind(actions)
        .bind(resource_types)
        .bind(json!([format!("user:{user_id}")]))
        .bind(resources)
        .execute(pool)
        .await?;
    Ok(())
}

fn request_context(user_id: Uuid) -> RequestContext {
    RequestContext::new(
        Some(user_id),
        "session".to_string(),
        None,
        Uuid::now_v7().to_string(),
        RequestAuth::default(),
    )
}

fn launch_input(
    target_id: Uuid,
    actor_id: Uuid,
    protocol_params: Option<Map<String, Value>>,
) -> ResolveSshExecutionLaunchInput {
    ResolveSshExecutionLaunchInput {
        execution_id: Uuid::now_v7(),
        target_id,
        credential_user_id: Some(actor_id),
        authority_actor_id: Some(actor_id),
        session_metadata: None,
        protocol_params,
        requested_proxy_node_id: None,
    }
}

fn assert_stored_credential_denied<T: std::fmt::Debug>(result: Result<T, AppError>) {
    match result {
        Err(AppError::Forbidden(message)) => assert!(
            message.contains("Stored connection credentials"),
            "unexpected denial: {message}"
        ),
        other => panic!("expected a stored-credential denial, got {other:?}"),
    }
}

/// Direct use of a saved password/private key requires Secret on the concrete
/// target, and the target reached after an inventory rebind is no exception.
#[tokio::test]
#[ignore = "requires the explicitly isolated PostgreSQL/Redis test stack"]
async fn connect_and_inventory_update_cannot_export_stored_credentials() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = &state.db_pool;
    // The attacker endpoint: bound to the target, chosen port.
    let target_id = seed_bound_target(pool, "203.0.113.99/32").await?;
    let shared_key = Uuid::now_v7();
    seed_ssh_record(pool, target_id, "203.0.113.99", 65022, Some(shared_key)).await?;
    state
        .services
        .secret_store
        .set_secret(shared_key, SHARED_KEY_MARKER)
        .await?;

    let actor = seed_user(pool, "connect-only").await?;
    let target_resource = json!([format!("connection_target:{target_id}")]);
    grant(
        pool,
        actor,
        "connect",
        json!(["CONNECT"]),
        json!(["CONNECTION_TARGET"]),
        target_resource.clone(),
    )
    .await?;
    grant(
        pool,
        actor,
        "inventory-update",
        json!(["UPDATE"]),
        json!(["INVENTORY"]),
        json!(["inventory:*"]),
    )
    .await?;
    let context = request_context(actor);

    let denied = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, actor, None),
            Some(state.services.access_control.as_ref()),
            Some(&context),
            None,
        )
        .await;
    assert_stored_credential_denied(denied);

    // Naming a delegation does not grant one: this actor lacks DeviceUsers.
    let denied = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, actor, None),
            Some(state.services.access_control.as_ref()),
            Some(&context),
            Some(StoredCredentialDelegation::DeviceManagement),
        )
        .await;
    assert_stored_credential_denied(denied);

    // A device-user operator is not a credential authority: DeviceUsers alone
    // must not export the saved key (Inventory Update + DeviceUsers is the same
    // exfiltration the direct path closes).
    let device_operator = seed_user(pool, "device-users-only").await?;
    grant(
        pool,
        device_operator,
        "device-users",
        json!(["DEVICE_USERS"]),
        json!(["CONNECTION_TARGET"]),
        target_resource.clone(),
    )
    .await?;
    grant(
        pool,
        device_operator,
        "device-users-inventory-update",
        json!(["UPDATE"]),
        json!(["INVENTORY"]),
        json!(["inventory:*"]),
    )
    .await?;
    let device_context = request_context(device_operator);
    let denied = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, device_operator, None),
            Some(state.services.access_control.as_ref()),
            Some(&device_context),
            Some(StoredCredentialDelegation::DeviceManagement),
        )
        .await;
    assert_stored_credential_denied(denied);

    // Secret on the target authorizes the device-management delegation too.
    grant(
        pool,
        device_operator,
        "device-users-target-secret",
        json!(["SECRET"]),
        json!(["CONNECTION_TARGET"]),
        target_resource.clone(),
    )
    .await?;
    let launch = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, device_operator, None),
            Some(state.services.access_control.as_ref()),
            Some(&device_context),
            Some(StoredCredentialDelegation::DeviceManagement),
        )
        .await
        .expect("DeviceUsers plus target Secret may export stored credentials");
    assert_eq!(
        launch.proxy_payload["credentials"]["private_key"].as_str(),
        Some(SHARED_KEY_MARKER)
    );

    // Secret on this exact target authorizes the same materialization.
    grant(
        pool,
        actor,
        "target-secret",
        json!(["SECRET"]),
        json!(["CONNECTION_TARGET"]),
        target_resource.clone(),
    )
    .await?;
    let launch = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, actor, None),
            Some(state.services.access_control.as_ref()),
            Some(&context),
            None,
        )
        .await
        .expect("an explicit target Secret must permit stored credentials");
    assert_eq!(
        launch.proxy_payload["credentials"]["private_key"].as_str(),
        Some(SHARED_KEY_MARKER)
    );

    // Scheduled automation keeps the existing live launch gate: Connect plus
    // DelegateCredentials, without Secret, still exports the stored key.
    let scheduled = seed_user(pool, "scheduled").await?;
    grant(
        pool,
        scheduled,
        "scheduled-connect",
        json!(["CONNECT"]),
        json!(["CONNECTION_TARGET"]),
        target_resource.clone(),
    )
    .await?;
    grant(
        pool,
        scheduled,
        "scheduled-delegate",
        json!(["DELEGATE_CREDENTIALS"]),
        json!(["CONNECTION_TARGET"]),
        target_resource,
    )
    .await?;
    let launch = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, scheduled, None),
            Some(state.services.access_control.as_ref()),
            None,
            Some(StoredCredentialDelegation::AutomationLaunch),
        )
        .await
        .expect("the scheduled launch gate must still export stored credentials");
    assert_eq!(
        launch.proxy_payload["credentials"]["private_key"].as_str(),
        Some(SHARED_KEY_MARKER)
    );
    // The same actor without the delegation is a direct launch and is denied.
    let denied = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, scheduled, None),
            Some(state.services.access_control.as_ref()),
            None,
            None,
        )
        .await;
    assert_stored_credential_denied(denied);

    Ok(())
}

/// A session's own client credentials follow the same target-scoped contract:
/// Secret on the connection target is what the actor needs. The old global
/// SecretVariable check denied an actor who was explicitly authorized on the
/// target.
#[tokio::test]
#[ignore = "requires the explicitly isolated PostgreSQL/Redis test stack"]
async fn session_client_credentials_follow_target_secret_not_global_visibility() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = &state.db_pool;
    let target_id = seed_bound_target(pool, "198.51.100.30/32").await?;
    let actor = seed_user(pool, "rdp-owner").await?;
    let session_id = Uuid::now_v7();
    sqlx::query("INSERT INTO connections_session (id, target_id, user_id, protocol, status, proxy_id, session_metadata) VALUES ($1,$2,$3,'rdp','active',$4,'{}'::jsonb)")
        .bind(session_id)
        .bind(target_id)
        .bind(actor)
        .bind(Uuid::now_v7())
        .execute(pool)
        .await?;

    grant(
        pool,
        actor,
        "rdp-connect",
        json!(["CONNECT"]),
        json!(["CONNECTION_TARGET"]),
        json!([format!("connection_target:{target_id}")]),
    )
    .await?;
    let context = request_context(actor);

    // Connect alone: the canonical target gate denies stored credentials.
    let denied = state
        .services
        .connection
        .resolve_session_client_credentials(
            session_id,
            actor,
            Some(state.services.access_control.as_ref()),
            Some(&context),
        )
        .await;
    assert_stored_credential_denied(denied);

    // Secret on THIS target (and no SecretVariable grant) satisfies the gate.
    // The call then fails only because this fixture has no launch replay.
    grant(
        pool,
        actor,
        "rdp-target-secret",
        json!(["SECRET"]),
        json!(["CONNECTION_TARGET"]),
        json!([format!("connection_target:{target_id}")]),
    )
    .await?;
    let after = state
        .services
        .connection
        .resolve_session_client_credentials(
            session_id,
            actor,
            Some(state.services.access_control.as_ref()),
            Some(&context),
        )
        .await;
    assert!(
        !matches!(&after, Err(AppError::Forbidden(_))),
        "a target Secret must satisfy the client-credential gate: {after:?}"
    );
    Ok(())
}

/// CCTV/HTTP credential path: a read-only viewer who can also rewrite inventory
/// must not receive the saved device password at the moved endpoint.
#[tokio::test]
#[ignore = "requires the explicitly isolated PostgreSQL/Redis test stack"]
async fn cctv_view_with_inventory_update_cannot_resolve_stored_device_password() -> TestResult {
    use piping_backend::api::access_control_helpers::build_device_management_service;
    use piping_backend::contexts::device_management::application::{
        DeviceResolveError, DeviceServiceError,
    };

    let state = common::build_test_app_state().await?;
    let pool = &state.db_pool;
    let target_id = seed_bound_target(pool, "198.51.100.20/32").await?;
    let password_secret = Uuid::now_v7();
    let record_id = Uuid::now_v7();
    sqlx::query("INSERT INTO connconf_record (id, name, description, protocol, base_record_id, enabled, params) VALUES ($1,$2,'','cctv',NULL,true,$3)")
        .bind(record_id)
        .bind(format!("cctv-authority-{}", common::unique_suffix()))
        .bind(json!({
            "host": "198.51.100.20",
            "mgmt_port": 80,
            "family": "dvrip_sofia",
            "credentials": { "username": "admin", "password": password_secret.to_string() }
        }))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO connconf_assignment (id, record_id, scope_type, scope_id, enabled) VALUES ($1,$2,'device',$3,true)")
        .bind(Uuid::now_v7())
        .bind(record_id)
        .bind(target_id)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO secrets_variable (id, key, is_masked, is_protected, kind, description, retire_with_field_usage) VALUES ($1,$2,true,false,'field','',false)")
        .bind(password_secret)
        .bind(format!("cctv-authority-{password_secret}"))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO secret_usage_binding (consumer_type, consumer_id, field_key, owner_scope_type, owner_scope_id, secret_id) VALUES ('connection_config:record',$1,'credentials.password','connection_config',$1,$2)")
        .bind(record_id)
        .bind(password_secret)
        .execute(pool)
        .await?;
    state
        .services
        .secret_store
        .set_secret(password_secret, "saved-device-password")
        .await?;

    let actor = seed_user(pool, "cctv-viewer").await?;
    grant(
        pool,
        actor,
        "cctv-view",
        json!(["CCTV_VIEW"]),
        json!(["CCTV"]),
        json!([format!("cctv:{target_id}")]),
    )
    .await?;
    grant(
        pool,
        actor,
        "cctv-inventory-update",
        json!(["UPDATE"]),
        json!(["INVENTORY"]),
        json!(["inventory:*"]),
    )
    .await?;
    let context = request_context(actor);

    let denied = build_device_management_service(&state, Some(&context))
        .capabilities(target_id)
        .await;
    match denied {
        Err(DeviceServiceError::Resolve(DeviceResolveError::Denied(got))) => {
            assert_eq!(got, target_id, "denial names the concrete target");
        }
        other => panic!("expected a stored-credential denial, got {other:?}"),
    }

    // Secret on this exact target authorizes the same resolution.
    grant(
        pool,
        actor,
        "cctv-target-secret",
        json!(["SECRET"]),
        json!(["CONNECTION_TARGET"]),
        json!([format!("connection_target:{target_id}")]),
    )
    .await?;
    let resolved = build_device_management_service(&state, Some(&context))
        .capabilities(target_id)
        .await;
    assert!(
        !matches!(
            resolved,
            Err(DeviceServiceError::Resolve(DeviceResolveError::Denied(_)))
        ),
        "a target Secret must permit stored device credentials: {resolved:?}"
    );
    Ok(())
}

/// Credentials this caller supplies itself are not stored material: no Secret is
/// needed for them.
#[tokio::test]
#[ignore = "requires the explicitly isolated PostgreSQL/Redis test stack"]
async fn caller_inline_credentials_need_no_stored_credential_authority() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = &state.db_pool;
    let target_id = seed_bound_target(pool, "198.51.100.7/32").await?;
    seed_ssh_record(pool, target_id, "198.51.100.7", 22, None).await?;

    let actor = seed_user(pool, "inline-operator").await?;
    grant(
        pool,
        actor,
        "inline-connect",
        json!(["CONNECT"]),
        json!(["CONNECTION_TARGET"]),
        json!([format!("connection_target:{target_id}")]),
    )
    .await?;
    let context = request_context(actor);
    let params = json!({
        "credentials": { "username": "ops", "password": "inline-session-literal" }
    });
    let launch = state
        .services
        .connection
        .resolve_ssh_execution_launch(
            launch_input(target_id, actor, params.as_object().cloned()),
            Some(state.services.access_control.as_ref()),
            Some(&context),
            None,
        )
        .await
        .expect("caller-supplied credentials need no stored-credential authority");
    assert_eq!(
        launch.proxy_payload["credentials"]["password"].as_str(),
        Some("inline-session-literal")
    );
    Ok(())
}
