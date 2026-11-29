//! PIP-368 template-run step mutation authorization.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, unique_suffix,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn call(
    harness: &isolated_app::Harness,
    method: &str,
    path: &str,
    body: Value,
    cookie: &str,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.to_string();
    let (status, bytes) = request(&harness.app, method, path, Some(&payload), Some(cookie)).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn restricted_cookie(harness: &isolated_app::Harness) -> TestResult<(Uuid, String)> {
    let pool = &harness.state.db_pool;
    let user = Uuid::now_v7();
    let username = format!("pip368-template-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let role = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_role (id,name,description) VALUES ($1,$2,NULL)")
        .bind(role)
        .bind(format!("pip368-template-{role}"))
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id,user_id,group_id,role_id) VALUES ($1,$2,NULL,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,'allow','[\"CREATE\"]','[\"INVENTORY\"]',$3,$4,'[\"inventory:*\"]',true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("pip368-template-{}", unique_suffix()))
    .bind(json!({"attributes": {"object_type": "dcim.site", "status": "active"}}))
    .bind(json!([format!("role:{role}")]))
    .execute(pool)
    .await?;
    let mut redis = common::build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let cookie = login_and_get_cookie(&harness.app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted login")?;
    Ok((role, cookie))
}

async fn allow_template_read(
    harness: &isolated_app::Harness,
    role: Uuid,
    template_id: Uuid,
) -> TestResult {
    let (status, body) = call(
        harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        json!({
            "name": format!("pip368-template-read-{}", unique_suffix()),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["INVENTORY"],
            "resources": [format!("inventory:{template_id}")],
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "enabled": true,
        }),
        &harness.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(())
}

async fn template(harness: &isolated_app::Harness, name: &str, status: &str) -> TestResult<Uuid> {
    let (status_code, body) = call(
        harness,
        "POST",
        "/api/v1/inventory/templates",
        json!({
            "name": name,
            "status": "active",
            "steps": [{
                "step_key": "site",
                "resource_type": "site",
                "operation": "create",
                "payload_template": {"name": name, "status": status},
            }],
        }),
        &harness.cookie,
    )
    .await?;
    assert_eq!(status_code, StatusCode::CREATED, "{body}");
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("template id")?)?)
}

async fn template_with_steps(
    harness: &isolated_app::Harness,
    name: &str,
    steps: Value,
) -> TestResult<Uuid> {
    let (status_code, body) = call(
        harness,
        "POST",
        "/api/v1/inventory/templates",
        json!({"name": name, "status": "active", "steps": steps}),
        &harness.cookie,
    )
    .await?;
    assert_eq!(status_code, StatusCode::CREATED, "{body}");
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("template id")?)?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_run_step_create_uses_candidate_policy_without_coarse_grant() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let active_name = format!("template-step-active-{suffix}");
    let active_template = template(&harness, &active_name, "active").await?;
    allow_template_read(&harness, role, active_template).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{active_template}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(1), "{run}");
    let created: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&active_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(created, 1);

    let planned_name = format!("template-step-planned-{suffix}");
    let planned_template = template(&harness, &planned_name, "planned").await?;
    allow_template_read(&harness, role, planned_template).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{planned_template}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    let denied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&planned_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(denied, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_hidden_name_reference_denied_without_row() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let tenant_name = format!("hidden-tenant-{suffix}");
    let tenant_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id,custom_field_data,name,slug,description,comments) \
         VALUES ($1,'{}',$2,$2,'','')",
    )
    .bind(tenant_id)
    .bind(&tenant_name)
    .execute(&harness.state.db_pool)
    .await?;
    let site_name = format!("hidden-ref-site-{suffix}");
    let template_id = template_with_steps(
        &harness,
        &format!("hidden-ref-template-{suffix}"),
        json!([{
            "step_key": "site",
            "resource_type": "site",
            "operation": "create",
            "payload_template": {"name": site_name, "status": "active", "tenant": tenant_name},
        }]),
    )
    .await?;
    allow_template_read(&harness, role, template_id).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let site_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&site_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(site_rows, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_previous_success_and_denied_step_leave_no_orphan() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let first = format!("partial-first-{suffix}");
    let second = format!("partial-second-{suffix}");
    let template_id = template_with_steps(
        &harness,
        &format!("partial-template-{suffix}"),
        json!([
            {"step_key": "first", "resource_type": "site", "operation": "create",
             "payload_template": {"name": first, "status": "active"}},
            {"step_key": "second", "resource_type": "site", "operation": "create",
             "depends_on_step_keys": ["first"],
             "payload_template": {"name": second, "status": "planned"}},
        ]),
    )
    .await?;
    allow_template_read(&harness, role, template_id).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(1), "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    let first_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&first)
        .fetch_one(&harness.state.db_pool)
        .await?;
    let second_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&second)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(first_rows, 1);
    assert_eq!(second_rows, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_set_primary_requires_existing_host_update() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let (device, _) = common::seed_device(&harness.state.db_pool, "template-primary").await?;
    let interface = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_interface (id,custom_field_data,name,label,description,mark_connected,enabled,_name,type,mgmt_only,device_id) \
         VALUES ($1,'{}','eth0','eth0','',false,true,'eth0','virtual',false,$2)",
    )
    .bind(interface)
    .bind(device)
    .execute(&harness.state.db_pool)
    .await?;
    let suffix = unique_suffix();
    let address = format!(
        "10.239.{}.{}/32",
        (Uuid::now_v7().as_u128() >> 8) % 250 + 2,
        Uuid::now_v7().as_u128() % 250 + 2
    );
    let denied_template = template_with_steps(
        &harness,
        &format!("primary-denied-{suffix}"),
        json!([{
            "step_key": "ip",
            "resource_type": "ip_address",
            "operation": "create",
            "payload_template": {"address": address, "interface_id": interface, "set_primary": true},
        }]),
    )
    .await?;
    allow_template_read(&harness, role, denied_template).await?;
    // This typed Create fixture is not publicly authorable until adoption.
    allow_policy(
        &harness,
        role,
        &format!("template-ip-create-{suffix}"),
        &["CREATE"],
        &["inventory:*".to_owned()],
        Some(json!({"object_type": "ipam.ipaddress", "status": "active"})),
    )
    .await?;
    refresh_policy_cache(&harness).await?;
    let (status, body) = call(
        &harness,
        "POST",
        &format!("/api/v1/admin/access-control/policies"),
        json!({
            "name": format!("template-interface-read-{suffix}"),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["INVENTORY"],
            "resources": [format!("inventory:{interface}")],
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "enabled": true,
        }),
        &harness.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{denied_template}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    let ip_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet")
            .bind(&address)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(ip_count, 0);
    let pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert!(pointer.is_none());

    let allowed_address = format!(
        "10.238.{}.{}/32",
        (Uuid::now_v7().as_u128() >> 8) % 250 + 2,
        Uuid::now_v7().as_u128() % 250 + 2
    );
    let allowed_template = template_with_steps(
        &harness,
        &format!("primary-allowed-{suffix}"),
        json!([{
            "step_key": "ip",
            "resource_type": "ip_address",
            "operation": "create",
            "payload_template": {"address": allowed_address, "interface_id": interface, "set_primary": true},
        }]),
    )
    .await?;
    allow_template_read(&harness, role, allowed_template).await?;
    let (status, body) = call(
        &harness,
        "POST",
        &format!("/api/v1/admin/access-control/policies"),
        json!({
            "name": format!("template-host-update-{suffix}"),
            "effect": "allow",
            "actions": ["UPDATE"],
            "resource_types": ["INVENTORY"],
            "resources": [format!("inventory:{device}")],
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "enabled": true,
        }),
        &harness.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{allowed_template}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(1), "{run}");
    let pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id=$1")
            .bind(device)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert!(pointer.is_some());
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_interface_create_allowed_but_host_read_denied_writes_nothing() -> TestResult
{
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let (device, _) = common::seed_device(&harness.state.db_pool, "template-interface-ref").await?;
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,'allow','[\"CREATE\"]','[\"INVENTORY\"]',$3,$4,'[\"inventory:*\"]',true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("template-interface-create-{}", unique_suffix()))
    .bind(json!({"attributes": {"object_type": "dcim.interface"}}))
    .bind(json!([format!("role:{role}")]))
    .execute(&harness.state.db_pool)
    .await?;
    let mut redis = common::build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let suffix = unique_suffix();
    let interface_name = format!("denied-interface-{suffix}");
    let template_id = template_with_steps(
        &harness,
        &format!("interface-ref-template-{suffix}"),
        json!([{
            "step_key": "interface",
            "resource_type": "device_interface",
            "operation": "create",
            "payload_template": {"name": interface_name, "device_id": device},
        }]),
    )
    .await?;
    allow_template_read(&harness, role, template_id).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_interface WHERE name=$1")
        .bind(&interface_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(rows, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_location_tenant_read_denied_writes_nothing() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let site_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id,custom_field_data,name,slug,status,facility,description,physical_address,shipping_address,comments) \
         VALUES ($1,'{}',$2,$2,'active','','','','','')",
    )
    .bind(site_id)
    .bind(format!("location-site-{suffix}"))
    .execute(&harness.state.db_pool)
    .await?;
    let tenant_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_tenant (id,custom_field_data,name,slug,description,comments) \
         VALUES ($1,'{}',$2,$2,'','')",
    )
    .bind(tenant_id)
    .bind(format!("location-tenant-{suffix}"))
    .execute(&harness.state.db_pool)
    .await?;
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,'allow','[\"CREATE\"]','[\"INVENTORY\"]',$3,$4,'[\"inventory:*\"]',true)",
    )
    .bind(Uuid::now_v7())
    .bind(format!("template-location-create-{suffix}"))
    .bind(json!({"attributes": {"object_type": "dcim.location"}}))
    .bind(json!([format!("role:{role}")]))
    .execute(&harness.state.db_pool)
    .await?;
    let mut redis = common::build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    // Site reference is independently readable; tenant is not.
    let (status, body) = call(
        &harness,
        "POST",
        "/api/v1/admin/access-control/policies",
        json!({
            "name": format!("template-location-site-read-{suffix}"),
            "effect": "allow",
            "actions": ["READ"],
            "resource_types": ["INVENTORY"],
            "resources": [format!("inventory:{site_id}")],
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "enabled": true,
        }),
        &harness.cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let location_name = format!("denied-location-{suffix}");
    let template_id = template_with_steps(
        &harness,
        &format!("location-ref-template-{suffix}"),
        json!([{
            "step_key": "location",
            "resource_type": "location",
            "operation": "create",
            "payload_template": {
                "name": location_name,
                "slug": location_name,
                "site_id": site_id,
                "tenant_id": tenant_id,
            },
        }]),
    )
    .await?;
    allow_template_read(&harness, role, template_id).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_location WHERE name=$1")
        .bind(&location_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(rows, 0);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

async fn refresh_policy_cache(harness: &isolated_app::Harness) -> TestResult {
    let mut redis = common::build_test_redis().await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

async fn allow_policy(
    harness: &isolated_app::Harness,
    role: Uuid,
    name: &str,
    actions: &[&str],
    resources: &[String],
    attributes: Option<Value>,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id,name,effect,actions,resource_types,constraints,subjects,resources,enabled) \
         VALUES ($1,$2,'allow',$3,$4,$5,$6,$7,true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(json!(actions))
    .bind(json!(["INVENTORY"]))
    .bind(attributes.map(|attributes| json!({ "attributes": attributes })))
    .bind(json!([format!("role:{role}")]))
    .bind(json!(resources))
    .execute(&harness.state.db_pool)
    .await?;
    Ok(())
}

async fn seed_site(pool: &sqlx::PgPool, name: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_site (id,custom_field_data,name,slug,status,facility,description,physical_address,shipping_address,comments) \
         VALUES ($1,'{}',$2,$2,'active','','','','','')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn site_content_type(pool: &sqlx::PgPool) -> TestResult<Uuid> {
    let existing: Option<Uuid> = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='site' LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO inventory_content_type (id,app_label,model) VALUES ($1,'dcim','site')",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(id)
}

fn unique_address(second_octet: u8) -> String {
    format!(
        "10.{second_octet}.{}.{}/32",
        (Uuid::now_v7().as_u128() >> 8) % 250 + 2,
        Uuid::now_v7().as_u128() % 250 + 2
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_tunnel_outside_ip_create_denied_leaves_no_ip_or_termination() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let site_id = seed_site(&harness.state.db_pool, &format!("outside-ip-site-{suffix}")).await?;
    let content_type_id = site_content_type(&harness.state.db_pool).await?;
    let tunnel_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO vpn_tunnel (id,custom_field_data,name,status,encapsulation,description,comments) \
         VALUES ($1,'{}',$2,'active','ipsec-tunnel','','')",
    )
    .bind(tunnel_id)
    .bind(format!("outside-ip-tunnel-{suffix}"))
    .execute(&harness.state.db_pool)
    .await?;
    allow_policy(
        &harness,
        role,
        &format!("outside-ip-termination-create-{suffix}"),
        &["CREATE"],
        &["inventory:*".to_string()],
        Some(json!({"object_type": "vpn.tunneltermination"})),
    )
    .await?;
    allow_policy(
        &harness,
        role,
        &format!("outside-ip-reference-read-{suffix}"),
        &["READ"],
        &["inventory:*".to_string()],
        None,
    )
    .await?;
    refresh_policy_cache(&harness).await?;

    let denied_address = unique_address(236);
    let denied_template = template_with_steps(
        &harness,
        &format!("outside-ip-denied-{suffix}"),
        json!([{
            "step_key": "termination",
            "resource_type": "tunnel_termination",
            "operation": "create",
            "payload_template": {
                "role": "peer",
                "tunnel_id": tunnel_id,
                "termination_type_id": content_type_id,
                "termination_id": site_id,
                "outside_ip": denied_address,
            },
        }]),
    )
    .await?;
    allow_template_read(&harness, role, denied_template).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{denied_template}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(0), "{run}");
    let denied_ips: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ipam_ipaddress WHERE address=$1::inet")
            .bind(&denied_address)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(denied_ips, 0);
    let denied_terminations: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM vpn_tunneltermination WHERE tunnel_id=$1")
            .bind(tunnel_id)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(denied_terminations, 0);

    allow_policy(
        &harness,
        role,
        &format!("outside-ip-address-create-{suffix}"),
        &["CREATE"],
        &["inventory:*".to_string()],
        Some(json!({"object_type": "ipam.ipaddress"})),
    )
    .await?;
    refresh_policy_cache(&harness).await?;
    let allowed_address = unique_address(235);
    let allowed_template = template_with_steps(
        &harness,
        &format!("outside-ip-allowed-{suffix}"),
        json!([{
            "step_key": "termination",
            "resource_type": "tunnel_termination",
            "operation": "create",
            "payload_template": {
                "role": "peer",
                "tunnel_id": tunnel_id,
                "termination_type_id": content_type_id,
                "termination_id": site_id,
                "outside_ip": allowed_address,
            },
        }]),
    )
    .await?;
    allow_template_read(&harness, role, allowed_template).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{allowed_template}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(1), "{run}");
    let created_ip: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM ipam_ipaddress WHERE address=$1::inet")
            .bind(&allowed_address)
            .fetch_one(&harness.state.db_pool)
            .await?;
    let created_ip = created_ip.ok_or("allowed outside_ip was not created")?;
    let termination_ip: Option<Uuid> =
        sqlx::query_scalar("SELECT outside_ip_id FROM vpn_tunneltermination WHERE tunnel_id=$1")
            .bind(tunnel_id)
            .fetch_one(&harness.state.db_pool)
            .await?;
    assert_eq!(termination_ip, Some(created_ip));
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_duplicate_contact_assignment_is_noop_and_keeps_prior_success() -> TestResult
{
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let object_site = seed_site(
        &harness.state.db_pool,
        &format!("assignment-object-{suffix}"),
    )
    .await?;
    let object_type_id = site_content_type(&harness.state.db_pool).await?;
    let contact_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contact (id,custom_field_data,name,title,phone,email,address,comments,link,description) \
         VALUES ($1,'{}',$2,'','','','','','','')",
    )
    .bind(contact_id)
    .bind(format!("assignment-contact-{suffix}"))
    .execute(&harness.state.db_pool)
    .await?;
    let contact_role_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contactrole (id,custom_field_data,name,slug,description,comments) \
         VALUES ($1,'{}',$2,$2,'','')",
    )
    .bind(contact_role_id)
    .bind(format!("assignment-role-{suffix}"))
    .execute(&harness.state.db_pool)
    .await?;
    let existing_assignment = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contactassignment (id,object_id,priority,contact_id,object_type_id,role_id,custom_field_data) \
         VALUES ($1,$2,'primary',$3,$4,$5,'{}')",
    )
    .bind(existing_assignment)
    .bind(object_site)
    .bind(contact_id)
    .bind(object_type_id)
    .bind(contact_role_id)
    .execute(&harness.state.db_pool)
    .await?;
    allow_policy(
        &harness,
        role,
        &format!("assignment-create-{suffix}"),
        &["CREATE"],
        &["inventory:*".to_string()],
        Some(json!({"object_type": "tenancy.contactassignment"})),
    )
    .await?;
    allow_policy(
        &harness,
        role,
        &format!("assignment-reference-read-{suffix}"),
        &["READ"],
        &["inventory:*".to_string()],
        None,
    )
    .await?;
    refresh_policy_cache(&harness).await?;

    let new_site_name = format!("assignment-first-{suffix}");
    let template_id = template_with_steps(
        &harness,
        &format!("assignment-template-{suffix}"),
        json!([
            {
                "step_key": "first",
                "resource_type": "site",
                "operation": "create",
                "payload_template": {"name": new_site_name, "status": "active"},
            },
            {
                "step_key": "second",
                "resource_type": "contact_assignment",
                "operation": "create",
                "payload_template": {
                    "object_type": "dcim.site",
                    "object_id": object_site,
                    "contact_id": contact_id,
                    "role_id": contact_role_id,
                    "priority": "primary",
                },
            },
        ]),
    )
    .await?;
    allow_template_read(&harness, role, template_id).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(2), "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(0), "{run}");
    let prior_site: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&new_site_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(prior_site, 1);
    let assignments: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM tenancy_contactassignment \
         WHERE object_type_id=$1 AND object_id=$2 AND contact_id=$3 AND role_id=$4",
    )
    .bind(object_type_id)
    .bind(object_site)
    .bind(contact_id)
    .bind(contact_role_id)
    .fetch_all(&harness.state.db_pool)
    .await?;
    assert_eq!(assignments, vec![existing_assignment]);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_step_unique_conflict_after_previous_success_stays_skipped() -> TestResult {
    let harness = isolated_app::harness("pip368_template_policy", 8).await?;
    let (role, cookie) = restricted_cookie(&harness).await?;
    let suffix = unique_suffix();
    let duplicate_name = format!("conflict-site-{suffix}");
    let template_id = template_with_steps(
        &harness,
        &format!("conflict-template-{suffix}"),
        json!([
            {
                "step_key": "first",
                "resource_type": "site",
                "operation": "create",
                "payload_template": {"name": duplicate_name, "status": "active"},
            },
            {
                "step_key": "second",
                "resource_type": "site",
                "operation": "create",
                "on_conflict_policy": "skip",
                "payload_template": {"name": duplicate_name, "status": "active"},
            },
        ]),
    )
    .await?;
    allow_template_read(&harness, role, template_id).await?;
    let (status, run) = call(
        &harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        &cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["summary"]["succeeded_steps"], json!(1), "{run}");
    assert_eq!(run["summary"]["skipped_steps"], json!(1), "{run}");
    assert_eq!(run["summary"]["failed_steps"], json!(0), "{run}");
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name=$1")
        .bind(&duplicate_name)
        .fetch_one(&harness.state.db_pool)
        .await?;
    assert_eq!(rows, 1);
    isolated_app::shutdown(harness).await?;
    Ok(())
}
