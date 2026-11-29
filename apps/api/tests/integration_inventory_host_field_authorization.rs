mod common;

use axum::{Router, http::StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request, request_with_auth};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn user(
    pool: &sqlx::PgPool,
    app: &Router,
    grants: &[String],
    deny: &[String],
) -> TestResult<String> {
    let id = Uuid::now_v7();
    let name = format!("host-fields-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&name).bind(format!("{name}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    let subject = json!([format!("user:{id}")]);
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"CONNECTION_TARGET\"]',$2,'[]')")
        .bind(format!("{name}-ct")).bind(&subject).execute(pool).await?;
    if !grants.is_empty() {
        sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,$3)")
            .bind(format!("{name}-inventory")).bind(&subject).bind(json!(grants)).execute(pool).await?;
    }
    if !deny.is_empty() {
        sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'deny','[\"READ\"]','[\"INVENTORY\"]',$2,$3)")
            .bind(format!("{name}-deny")).bind(&subject).bind(json!(deny)).execute(pool).await?;
    }
    common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login failed".into())
}

async fn get(app: &Router, path: &str, cookie: &str) -> TestResult<(StatusCode, Value)> {
    let (status, bytes) = request(app, "GET", path, None, Some(cookie)).await?;
    Ok((status, serde_json::from_slice(&bytes)?))
}

async fn get_ok(app: &Router, path: &str, cookie: &str) -> TestResult<Value> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    Ok(serde_json::from_slice(&body)?)
}

async fn token_for(app: &Router, cookie: &str, name: &str) -> TestResult<String> {
    let payload = json!({"name":name,"scopes":[
        {"action":"read","resource_type":"connection_target"},
        {"action":"read","resource_type":"inventory","resource_pattern":"*"}
    ]});
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&payload.to_string()),
        Some(cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "restricted principal token issuance"
    );
    let body: Value = serde_json::from_slice(&body)?;
    Ok(body["token_value"].as_str().ok_or("token")?.to_owned())
}

async fn bearer_get(
    app: &Router,
    path: &str,
    token: &str,
    expected: StatusCode,
) -> TestResult<Value> {
    let (status, body) = request_with_auth(app, "GET", path, None, None, Some(token)).await?;
    assert_eq!(status, expected, "bearer request: {path}");
    Ok(serde_json::from_slice(&body)?)
}

fn list_path(endpoint: &str, prefix: &str, extra: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("search", prefix);
    for (key, value) in extra {
        query.append_pair(key, value);
    }
    format!("/api/v1/inventory/{endpoint}?{}", query.finish())
}

fn definitions_path(name: &str, extra: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("search", name).append_pair("limit", "1");
    for (key, value) in extra {
        query.append_pair(key, value);
    }
    format!("/api/v1/custom-fields?{}", query.finish())
}

async fn has_field(app: &Router, cookie: &str, context: &str, field: &str) -> TestResult<bool> {
    let (status, body) = get(
        app,
        &format!("/api/v1/inventory/list-fields?context={context}"),
        cookie,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(body["fields"]
        .as_array()
        .ok_or("fields")?
        .iter()
        .any(|item| item["field"] == field))
}

async fn seed_vm(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (custom_field_data,id,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot) VALUES ('{}',$1,$2,'active','','',0,0,'','inherit')")
        .bind(id).bind(format!("{prefix}-{}", common::unique_suffix())).execute(pool).await?;
    Ok(id)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn host_fields_respect_inventory_row_permissions_and_token_ceiling() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let prefix = format!("host-field-{}", common::unique_suffix());
    let (a, _) = common::seed_device(&pool, &prefix).await?;
    let (b, _) = common::seed_device(&pool, &prefix).await?;
    let (c, _) = common::seed_device(&pool, &prefix).await?;
    let vm_a = seed_vm(&pool, &prefix).await?;
    let vm_b = seed_vm(&pool, &prefix).await?;
    let (role, device_type): (Uuid, Uuid) =
        sqlx::query_as("SELECT role_id,device_type_id FROM dcim_device WHERE id=$1")
            .bind(a)
            .fetch_one(&pool)
            .await?;
    let name = format!("host_rank_{}", common::unique_suffix());
    let field = format!("cf_{name}");
    let definition: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,default_value) VALUES ($1,'integer','99'::jsonb) RETURNING id")
        .bind(&name).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE (app_label='dcim' AND model='device') OR (app_label='virtualization' AND model='virtualmachine')")
        .bind(definition).execute(&pool).await?;
    let device_ct: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='device'",
    )
    .fetch_one(&pool)
    .await?;
    let vm_ct: Uuid = sqlx::query_scalar("SELECT id FROM inventory_content_type WHERE app_label='virtualization' AND model='virtualmachine'").fetch_one(&pool).await?;
    let orphan_role = Uuid::now_v7();
    let orphan_name = format!("orphan_rank_{}", common::unique_suffix());
    sqlx::query("INSERT INTO dcim_devicerole (id,custom_field_data,name,slug,color,vm_role,description,level,lft,rght,tree_id,comments) VALUES ($1,'{}',$2,$2,'9e9e9e',false,'',0,0,0,0,'')")
        .bind(orphan_role).bind(format!("orphan-role-{orphan_role}")).execute(&pool).await?;
    let orphan_field: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type) VALUES ($1,'integer') RETURNING id",
    )
    .bind(&orphan_name)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
    )
    .bind(orphan_field)
    .bind(device_ct)
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO custom_field_device_role_selector(custom_field_id,device_role_id) VALUES ($1,$2)")
        .bind(orphan_field).bind(orphan_role).execute(&pool).await?;
    for (id, value) in [(a, json!(10)), (b, json!(2)), (c, json!(1))] {
        sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
            .bind(id)
            .bind(json!({&name:value}))
            .execute(&pool)
            .await?;
    }
    for (id, value) in [(vm_a, 10), (vm_b, 2)] {
        sqlx::query("UPDATE virtualization_virtualmachine SET custom_field_data=$2 WHERE id=$1")
            .bind(id)
            .bind(json!({&name:value}))
            .execute(&pool)
            .await?;
    }
    let app = piping_backend::app::build_router(state);
    let admin = common::login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let ct_only = user(&pool, &app, &[], &[]).await?;
    let holder = user(
        &pool,
        &app,
        &[
            format!("inventory:{role}"),
            format!("inventory:{device_type}"),
        ],
        &[],
    )
    .await?;
    let single = user(&pool, &app, &[format!("inventory:{a}")], &[]).await?;
    let full = user(&pool, &app, &["*".into()], &[]).await?;
    let denied = user(&pool, &app, &["*".into()], &[format!("inventory:{b}")]).await?;
    let vm_single = user(&pool, &app, &[format!("inventory:{vm_a}")], &[]).await?;
    let ordering = json!([{"field":field,"direction":"asc"}]).to_string();
    let device_list = list_path("devices", &prefix, &[]);
    let ordered = list_path("devices", &prefix, &[("ordering", &ordering)]);
    let filtered = list_path("devices", &prefix, &[(&field, "10")]);

    assert_eq!(
        get(&app, &device_list, &ct_only).await?.0,
        StatusCode::FORBIDDEN
    );
    assert!(!has_field(&app, &holder, "dcim.device", &field).await?);
    assert_eq!(
        get(&app, &format!("/api/v1/inventory/devices/{a}"), &holder)
            .await?
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, page) = get(&app, &device_list, &holder).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], 3);
    for row in page["items"].as_array().ok_or("items")? {
        assert!(row["custom_fields"].is_null());
    }
    assert_eq!(
        get(&app, &ordered, &holder).await?.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(&app, &filtered, &holder).await?.0,
        StatusCode::BAD_REQUEST
    );

    assert!(has_field(&app, &single, "dcim.device", &field).await?);
    assert!(!has_field(&app, &single, "virtualization.virtualmachine", &field).await?);
    let page = get_ok(&app, &ordered, &single).await?;
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"][0]["id"], a.to_string());
    assert_eq!(page["items"][0]["custom_fields"][&name], 10);
    for row in &page["items"].as_array().ok_or("items")?[1..] {
        assert!(row["custom_fields"].is_null());
    }
    let page = get_ok(&app, &filtered, &single).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], a.to_string());
    let empty = list_path(
        "devices",
        &prefix,
        &[(&field, "10"), ("limit", "1"), ("offset", "1")],
    );
    let page = get_ok(&app, &empty, &single).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"].as_array().ok_or("items")?.len(), 0);

    let page = get_ok(&app, &ordered, &full).await?;
    assert_eq!(page["items"][0]["id"], c.to_string());
    assert_eq!(page["items"][1]["id"], b.to_string());
    assert_eq!(page["items"][2]["id"], a.to_string());
    for path in [
        device_list.as_str(),
        "/api/v1/inventory/list-fields?context=dcim.device",
        filtered.as_str(),
        ordered.as_str(),
    ] {
        assert_eq!(get(&app, path, &denied).await?.0, StatusCode::FORBIDDEN);
    }

    let vm_ordered = list_path("virtual_machines", &prefix, &[("ordering", &ordering)]);
    assert!(has_field(&app, &vm_single, "virtualization.virtualmachine", &field).await?);
    let page = get_ok(&app, &vm_ordered, &vm_single).await?;
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"][0]["id"], vm_a.to_string());
    let page = get_ok(&app, &vm_ordered, &full).await?;
    assert_eq!(page["items"][0]["id"], vm_b.to_string());
    assert_eq!(page["items"][1]["id"], vm_a.to_string());

    sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
        .bind(b)
        .bind(json!({&name:"invalid hidden integer"}))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET custom_field_data=$2 WHERE id=$1")
        .bind(vm_b)
        .bind(json!({&name:"invalid hidden integer"}))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET custom_field_data='{}' WHERE id=$1")
        .bind(c)
        .execute(&pool)
        .await?;
    let page = get_ok(&app, &ordered, &single).await?;
    assert_eq!(page["items"][0]["id"], a.to_string());
    for row in &page["items"].as_array().ok_or("items")?[1..] {
        assert!(
            row["custom_fields"].is_null(),
            "denied rows must not expose default values"
        );
    }
    let page = get_ok(&app, &filtered, &single).await?;
    assert_eq!(page["total"], 1);
    let page = get_ok(&app, &vm_ordered, &vm_single).await?;
    assert_eq!(page["items"][0]["id"], vm_a.to_string());

    let payload = json!({"name":format!("narrow-{prefix}"),"scopes":[
        {"action":"read","resource_type":"connection_target"},
        {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{a}")}
    ]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&payload.to_string()),
        Some(&admin),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"].as_str().ok_or("token")?;
    bearer_get(&app, &ordered, token, StatusCode::FORBIDDEN).await?;

    let single_token = token_for(&app, &single, &format!("single-{prefix}")).await?;
    let holder_token = token_for(&app, &holder, &format!("holder-{prefix}")).await?;
    let device_ct = device_ct.to_string();
    let vm_ct = vm_ct.to_string();
    let device_definitions = definitions_path(&name, &[("object_type_id", &device_ct)]);
    let vm_definitions = definitions_path(&name, &[("object_type_id", &vm_ct)]);
    let global_definitions = definitions_path(&name, &[]);
    let proposed =
        json!({"content_type":"dcim.device","device_role_id":role,"device_type_id":device_type})
            .to_string();
    let proposed_definitions = definitions_path(&name, &[("subject", &proposed)]);
    for path in [
        &device_definitions,
        &vm_definitions,
        &global_definitions,
        &proposed_definitions,
    ] {
        let page = get_ok(&app, path, &holder).await?;
        assert_eq!(page["total"], 0);
        assert!(page["items"].as_array().ok_or("definitions")?.is_empty());
        let page = bearer_get(&app, path, &holder_token, StatusCode::OK).await?;
        assert_eq!(page["total"], 0);
        assert!(page["items"].as_array().ok_or("definitions")?.is_empty());
    }
    let definition_path = format!("/api/v1/custom-fields/{definition}");
    assert_eq!(
        get(&app, &definition_path, &holder).await?.0,
        StatusCode::NOT_FOUND
    );
    bearer_get(&app, &definition_path, &holder_token, StatusCode::NOT_FOUND).await?;
    let page = get_ok(&app, &device_definitions, &single).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], definition.to_string());
    let offset = definitions_path(&name, &[("object_type_id", &device_ct), ("offset", "1")]);
    let page = get_ok(&app, &offset, &single).await?;
    assert_eq!(page["total"], 1);
    assert!(page["items"].as_array().ok_or("definitions")?.is_empty());
    let page = get_ok(&app, &vm_definitions, &single).await?;
    assert_eq!(page["total"], 0);
    assert!(page["items"].as_array().ok_or("definitions")?.is_empty());
    let orphan = definitions_path(&orphan_name, &[("object_type_id", &device_ct)]);
    let page = get_ok(&app, &orphan, &full).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], orphan_field.to_string());
    let metadata_path = "/api/v1/inventory/list-fields?context=dcim.device";
    let metadata = bearer_get(&app, metadata_path, &single_token, StatusCode::OK).await?;
    assert!(
        metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == field)
    );
    let metadata = bearer_get(&app, metadata_path, &holder_token, StatusCode::OK).await?;
    assert!(
        !metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == field)
    );
    let page = bearer_get(&app, &ordered, &single_token, StatusCode::OK).await?;
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"][0]["id"], a.to_string());
    assert_eq!(page["items"][0]["custom_fields"][&name], 10);
    for row in &page["items"].as_array().ok_or("items")?[1..] {
        assert!(row["custom_fields"].is_null());
    }
    let page = bearer_get(&app, &filtered, &single_token, StatusCode::OK).await?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], a.to_string());
    let page = bearer_get(&app, &device_list, &holder_token, StatusCode::OK).await?;
    assert_eq!(page["total"], 3);
    for row in page["items"].as_array().ok_or("items")? {
        assert!(row["custom_fields"].is_null());
    }
    bearer_get(&app, &ordered, &holder_token, StatusCode::BAD_REQUEST).await?;
    bearer_get(&app, &filtered, &holder_token, StatusCode::BAD_REQUEST).await?;
    Ok(())
}
