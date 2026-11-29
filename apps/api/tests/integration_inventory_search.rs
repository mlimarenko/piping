mod common;

use axum::{Router, http::StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request, request_with_auth};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn search_path(params: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in params {
        query.append_pair(key, value);
    }
    format!("/api/v1/search?{}", query.finish())
}

async fn get(app: &Router, path: &str, cookie: &str) -> TestResult<(StatusCode, Value)> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

async fn page(app: &Router, path: &str, cookie: &str) -> TestResult<Value> {
    let (status, body) = get(app, path, cookie).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
    Ok(body)
}

fn inventory(body: &Value) -> TestResult<&Value> {
    body["categories"]
        .as_array()
        .ok_or("missing categories")?
        .iter()
        .find(|category| category["category"] == "inventory")
        .ok_or_else(|| "missing inventory category".into())
}

fn ids(body: &Value) -> TestResult<Vec<String>> {
    inventory(body)?["items"]
        .as_array()
        .ok_or("missing items")?
        .iter()
        .map(|item| {
            item["identity"]["object"]["object_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| "missing object id".into())
        })
        .collect()
}

async fn define_field(
    pool: &sqlx::PgPool,
    name: &str,
    kind: &str,
    secret: bool,
    visible: &str,
    default: Value,
) -> TestResult {
    let id: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,is_secret,ui_visible,default_value) VALUES ($1,$2,$3,$4,$5) RETURNING id")
        .bind(name).bind(kind).bind(secret).bind(visible).bind(default).fetch_one(pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'")
        .bind(id).execute(pool).await?;
    Ok(())
}

async fn user(pool: &sqlx::PgPool, app: &Router, grants: &[String]) -> TestResult<String> {
    let id = Uuid::now_v7();
    let name = format!("search-user-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&name).bind(format!("{name}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    let subject = json!([format!("user:{id}")]);
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"CONNECTION_TARGET\"]',$2,'[]')")
        .bind(format!("{name}-ct")).bind(&subject).execute(pool).await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,$3)")
        .bind(format!("{name}-inventory")).bind(&subject).bind(json!(grants)).execute(pool).await?;
    common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login failed".into())
}

async fn token(app: &Router, cookie: &str, name: &str, pattern: &str) -> TestResult<String> {
    let payload = json!({"name":name,"scopes":[
        {"action":"read","resource_type":"connection_target"},
        {"action":"read","resource_type":"inventory","resource_pattern":pattern}
    ]});
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&payload.to_string()),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let body: Value = serde_json::from_slice(&body)?;
    Ok(body["token_value"].as_str().ok_or("token")?.to_owned())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_search_requires_authentication_and_keeps_an_empty_scope_empty() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let path = search_path(&[("types", "dcim.device")]);
    let (status, _) = request(&app, "GET", &path, None, None).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let cookie = user(
        &state.db_pool,
        &app,
        &[format!("inventory:{}", Uuid::now_v7())],
    )
    .await?;
    let result = page(&app, &path, &cookie).await?;
    assert!(ids(&result)?.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_search_ranking_filters_and_pagination() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let term = format!("needle{suffix}");
    let (whole, _) = common::seed_device(&pool, &format!("rank-a-{suffix}")).await?;
    let (prefix, _) = common::seed_device(&pool, &format!("rank-b-{suffix}")).await?;
    let (substring, _) = common::seed_device(&pool, &format!("rank-c-{suffix}")).await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(whole)
        .fetch_one(&pool)
        .await?;
    for (id, name, serial) in [
        (whole, term.clone(), format!("serial{suffix}")),
        (prefix, format!("{term}extension"), String::new()),
        (substring, format!("x{term}x"), String::new()),
    ] {
        sqlx::query("UPDATE dcim_device SET name=$2,serial=$3 WHERE id=$1")
            .bind(id)
            .bind(name)
            .bind(serial)
            .execute(&pool)
            .await?;
    }
    sqlx::query("UPDATE dcim_site SET name=$2 WHERE id=$1")
        .bind(site)
        .bind(format!("{term} token"))
        .execute(&pool)
        .await?;
    let field = format!("rank_{suffix}");
    define_field(&pool, &field, "integer", false, "always", json!(0)).await?;
    sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
        .bind(whole)
        .bind(json!({&field:42}))
        .execute(&pool)
        .await?;
    let app = piping_backend::app::build_router(state);
    let admin = common::login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let path = search_path(&[("q", &term), ("types", "dcim.device,dcim.site")]);
    let result = page(&app, &path, &admin).await?;
    assert_eq!(inventory(&result)?["total"], 4);
    assert_eq!(
        ids(&result)?,
        vec![
            whole.to_string(),
            site.to_string(),
            prefix.to_string(),
            substring.to_string()
        ]
    );
    for (item, kind) in inventory(&result)?["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .zip(["whole_field", "exact_token", "prefix", "substring"])
    {
        assert!(
            item["matches"]
                .as_array()
                .ok_or("matches")?
                .iter()
                .any(|m| m["match_kind"] == kind),
            "{item}"
        );
    }
    let multi = format!("{term} serial{suffix}");
    let result = page(
        &app,
        &search_path(&[("q", &multi), ("types", "dcim.device")]),
        &admin,
    )
    .await?;
    assert_eq!(ids(&result)?, vec![whole.to_string()]);
    let filters = json!([{"field":format!("cf_{field}"),"op":"gte","value":42}]).to_string();
    let result = page(
        &app,
        &search_path(&[
            ("q", &term),
            ("types", "dcim.device"),
            ("filters", &filters),
        ]),
        &admin,
    )
    .await?;
    assert_eq!(inventory(&result)?["total"], 1);
    assert_eq!(ids(&result)?, vec![whole.to_string()]);
    let result = page(
        &app,
        &search_path(&[
            ("q", &term),
            ("types", "dcim.device,dcim.site"),
            ("limit", "2"),
            ("offset", "10"),
        ]),
        &admin,
    )
    .await?;
    assert_eq!(inventory(&result)?["total"], 4);
    assert!(ids(&result)?.is_empty());
    let result = page(&app, &search_path(&[]), &admin).await?;
    assert_eq!(inventory(&result)?["total"], 0);
    assert!(ids(&result)?.is_empty());
    for (key, value) in [
        ("types", "unknown"),
        (
            "filters",
            "[{\"field\":\"unknown\",\"op\":\"eq\",\"value\":1}]",
        ),
        (
            "filters",
            "[{\"field\":\"name\",\"op\":\"bogus\",\"value\":\"x\"}]",
        ),
    ] {
        assert_eq!(
            get(&app, &search_path(&[("q", &term), (key, value)]), &admin)
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_search_respects_host_field_permissions_and_pat_ceiling() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (a, _) = common::seed_device(&pool, &format!("search-auth-a-{suffix}")).await?;
    let (b, _) = common::seed_device(&pool, &format!("search-auth-b-{suffix}")).await?;
    let (role, device_type): (Uuid, Uuid) =
        sqlx::query_as("SELECT role_id,device_type_id FROM dcim_device WHERE id=$1")
            .bind(a)
            .fetch_one(&pool)
            .await?;
    let field = format!("visible_{suffix}");
    let secret = format!("secret_{suffix}");
    let hidden = format!("hidden_{suffix}");
    let visible_value = format!("visiblevalue{suffix}");
    let default_value = format!("defaultvalue{suffix}");
    let secret_value = format!("secretvalue{suffix}");
    let hidden_value = format!("hiddenvalue{suffix}");
    define_field(&pool, &field, "text", false, "always", json!(default_value)).await?;
    define_field(&pool, &secret, "text", true, "always", Value::Null).await?;
    define_field(&pool, &hidden, "text", false, "hidden", Value::Null).await?;
    sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
        .bind(a)
        .bind(json!({&field:&visible_value,&secret:&secret_value,&hidden:&hidden_value}))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET custom_field_data='{}' WHERE id=$1")
        .bind(b)
        .execute(&pool)
        .await?;
    let app = piping_backend::app::build_router(state);
    let admin = common::login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;
    let holder = user(
        &pool,
        &app,
        &[
            format!("inventory:{role}"),
            format!("inventory:{device_type}"),
        ],
    )
    .await?;
    let single = user(&pool, &app, &[format!("inventory:{a}")]).await?;
    let holder_name: String = sqlx::query_scalar("SELECT name FROM dcim_device WHERE id=$1")
        .bind(a)
        .fetch_one(&pool)
        .await?;
    for query in [
        &visible_value,
        &default_value,
        &secret_value,
        &hidden_value,
        &holder_name,
    ] {
        let path = search_path(&[("q", query), ("types", "dcim.device")]);
        let result = page(&app, &path, &holder).await?;
        assert_eq!(inventory(&result)?["total"], 0, "holder query {query}");
        assert!(ids(&result)?.is_empty());
    }
    for query in [&secret_value, &hidden_value] {
        let path = search_path(&[("q", query), ("types", "dcim.device")]);
        assert_eq!(inventory(&page(&app, &path, &admin).await?)?["total"], 0);
    }
    let visible_path = search_path(&[("q", &visible_value), ("types", "dcim.device")]);
    let result = page(&app, &visible_path, &single).await?;
    assert_eq!(inventory(&result)?["total"], 1);
    assert_eq!(ids(&result)?, vec![a.to_string()]);
    let default_path = search_path(&[("q", &default_value), ("types", "dcim.device")]);
    assert_eq!(
        inventory(&page(&app, &default_path, &single).await?)?["total"],
        0
    );
    let denied_filter =
        json!([{"field":format!("cf_{field}"),"op":"eq","value":visible_value}]).to_string();
    assert_eq!(
        get(
            &app,
            &search_path(&[("filters", &denied_filter), ("types", "dcim.device")]),
            &holder
        )
        .await?
        .0,
        StatusCode::BAD_REQUEST
    );
    let holder_token = token(&app, &holder, &format!("holder-{suffix}"), "*").await?;
    let (status, body) =
        request_with_auth(&app, "GET", &visible_path, None, None, Some(&holder_token)).await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(inventory(&result)?["total"], 0);
    let narrow = token(
        &app,
        &single,
        &format!("narrow-{suffix}"),
        &format!("inventory:{a}"),
    )
    .await?;
    // A pinned inventory PAT is a row-scoped grant: the row-predicate search
    // authorizes it per row (a collection gate would reject grants that correctly
    // cover only their own rows), so the answer is its object and nothing else.
    let (status, body) =
        request_with_auth(&app, "GET", &visible_path, None, None, Some(&narrow)).await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(ids(&result)?, vec![a.to_string()]);
    let wildcard = token(&app, &single, &format!("single-{suffix}"), "*").await?;
    let (status, body) =
        request_with_auth(&app, "GET", &visible_path, None, None, Some(&wildcard)).await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(ids(&result)?, vec![a.to_string()]);
    let (status, body) =
        request_with_auth(&app, "GET", &default_path, None, None, Some(&wildcard)).await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(inventory(&result)?["total"], 0);
    Ok(())
}

/// Whether the portal envelope carries a category group at all.
fn has_category(body: &Value, key: &str) -> bool {
    body["categories"]
        .as_array()
        .is_some_and(|groups| groups.iter().any(|group| group["category"] == key))
}

/// Portal search principal with a CONNECTION_TARGET read and, only when
/// `inventory_grants` is `Some`, an Inventory read policy scoped to those
/// resources. `None` means the caller has no inventory grant at all.
async fn portal_user(
    pool: &sqlx::PgPool,
    app: &Router,
    inventory_grants: Option<&[String]>,
) -> TestResult<String> {
    let id = Uuid::now_v7();
    let name = format!("portal-search-user-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&name).bind(format!("{name}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    let subject = json!([format!("user:{id}")]);
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"CONNECTION_TARGET\"]',$2,'[]')")
        .bind(format!("{name}-ct")).bind(&subject).execute(pool).await?;
    if let Some(grants) = inventory_grants {
        sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,$3)")
            .bind(format!("{name}-inventory")).bind(&subject).bind(json!(grants)).execute(pool).await?;
    }
    common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login failed".into())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn portal_search_omits_inventory_without_read_and_keeps_scoped_rows() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let marker = format!("portalprobe{suffix}");
    let (device, _) = common::seed_device(&pool, &format!("portal-{suffix}")).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE dcim_device SET description=$2 WHERE id=$1")
        .bind(device)
        .bind(&marker)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let app = piping_backend::app::build_router(state);
    let path = search_path(&[("q", &marker)]);

    // No inventory read: the category is omitted, not reported as an empty
    // authorized group with a zero count.
    let no_inventory = portal_user(&pool, &app, None).await?;
    let denied = page(&app, &path, &no_inventory).await?;
    assert!(
        !has_category(&denied, "inventory"),
        "inventory category must be omitted for a caller without inventory read: {denied}"
    );

    // A row-scoped grant makes the category available and returns exactly its row.
    let scoped = portal_user(&pool, &app, Some(&[format!("inventory:{device}")])).await?;
    let visible = page(&app, &path, &scoped).await?;
    let group = inventory(&visible)?;
    assert_eq!(group["total"], 1);
    assert_eq!(ids(&visible)?, vec![device.to_string()]);
    Ok(())
}

/// Portal principal whose CONNECTION_TARGET read is scoped to `ct_resources`
/// and whose INVENTORY read is scoped to `inventory_grants`. Returns the login
/// cookie and the connection-target policy name so one test can deny and revoke
/// exactly that grant.
async fn portal_user_with_connection_target(
    pool: &sqlx::PgPool,
    app: &Router,
    inventory_grants: &[String],
    ct_resources: &[String],
) -> TestResult<(String, String)> {
    let id = Uuid::now_v7();
    let name = format!("ct-qualified-user-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&name).bind(format!("{name}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    let subject = json!([format!("user:{id}")]);
    let policy = format!("{name}-ct");
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"CONNECTION_TARGET\"]',$2,$3)")
        .bind(&policy).bind(&subject).bind(json!(ct_resources)).execute(pool).await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,$3)")
        .bind(format!("{name}-inventory")).bind(&subject).bind(json!(inventory_grants)).execute(pool).await?;
    let cookie = common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login failed".to_string())?;
    Ok((cookie, policy))
}

/// Invalidate the resolved-policy cache the same way a policy publication does.
async fn bump_policy_version(state: &piping_backend::app::AppState) -> TestResult {
    let mut redis = state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

/// The canonical MCP `search.query` call returns the REST search envelope. The
/// MCP endpoint accepts only a personal API token bearer credential.
async fn mcp_search_body(app: &Router, bearer: &str, marker: &str) -> TestResult<Value> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "piping.rest.call_endpoint",
            "arguments": {
                "operation_id": "search.query",
                "query": {"q": marker, "types": "dcim.device"}
            }
        }
    });
    let (status, body) = request_with_auth(
        app,
        "POST",
        "/api/v1/mcp",
        Some(&payload.to_string()),
        None,
        Some(bearer),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "MCP HTTP status");
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        body["result"]["isError"],
        json!(false),
        "MCP result: {body}"
    );
    Ok(body["result"]["structuredContent"]["body"].clone())
}

/// A qualified `connection_target:<uuid>` grant admits that connection-target
/// identity on the canonical REST and MCP search surfaces, an explicit deny or a
/// different id withholds it, and the row's post-permission total and snippet are
/// unchanged by the connection-target decision.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn portal_search_matches_qualified_connection_target_and_its_revocation() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let marker = format!("ctqualified{suffix}");
    let (device, _) = common::seed_device(&pool, &format!("ctq-{suffix}")).await?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin='native'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE dcim_device SET description=$2 WHERE id=$1")
        .bind(device)
        .bind(&marker)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let app = piping_backend::app::build_router(state.clone());
    let path = search_path(&[("q", &marker), ("types", "dcim.device")]);
    let (cookie, policy) = portal_user_with_connection_target(
        &pool,
        &app,
        &[format!("inventory:{device}")],
        &[format!("connection_target:{device}")],
    )
    .await?;

    let allowed = page(&app, &path, &cookie).await?;
    let group = inventory(&allowed)?;
    assert_eq!(group["total"], 1, "allowed total: {allowed}");
    assert_eq!(ids(&allowed)?, vec![device.to_string()]);
    let item = &group["items"][0];
    assert_eq!(item["identity"]["connection_target_id"], json!(device));
    assert!(
        !item["matches"]
            .as_array()
            .ok_or("missing matches")?
            .is_empty(),
        "allowed snippet: {item}"
    );

    let bearer = token(
        &app,
        &cookie,
        &format!("ctq-token-{suffix}"),
        &format!("inventory:{device}"),
    )
    .await?;
    let mcp = mcp_search_body(&app, &bearer, &marker).await?;
    let mcp_group = inventory(&mcp)?;
    assert_eq!(mcp_group["total"], 1, "MCP total: {mcp}");
    assert_eq!(ids(&mcp)?, vec![device.to_string()]);
    assert_eq!(
        mcp_group["items"][0]["identity"]["connection_target_id"],
        json!(device)
    );

    // An explicit deny on the same qualified id withholds the connection-target
    // identity; the inventory row, its total and its snippet stay.
    sqlx::query("UPDATE rbac_policy SET effect='deny' WHERE name=$1")
        .bind(&policy)
        .execute(&pool)
        .await?;
    bump_policy_version(&state).await?;
    let denied = page(&app, &path, &cookie).await?;
    assert_eq!(inventory(&denied)?["total"], 1);
    assert_eq!(
        inventory(&denied)?["items"][0]["identity"]["connection_target_id"],
        Value::Null
    );
    assert!(
        !inventory(&denied)?["items"][0]["matches"]
            .as_array()
            .ok_or("missing matches")?
            .is_empty()
    );

    // A grant for another qualified id never admits this row.
    sqlx::query("UPDATE rbac_policy SET effect='allow', resources=$2 WHERE name=$1")
        .bind(&policy)
        .bind(json!([format!("connection_target:{}", Uuid::now_v7())]))
        .execute(&pool)
        .await?;
    bump_policy_version(&state).await?;
    let other = page(&app, &path, &cookie).await?;
    assert_eq!(inventory(&other)?["total"], 1);
    assert_eq!(
        inventory(&other)?["items"][0]["identity"]["connection_target_id"],
        Value::Null
    );

    // A bare id pattern keeps its bare-id meaning: no widening, no regression.
    sqlx::query("UPDATE rbac_policy SET resources=$2 WHERE name=$1")
        .bind(&policy)
        .bind(json!([device.to_string()]))
        .execute(&pool)
        .await?;
    bump_policy_version(&state).await?;
    let bare = page(&app, &path, &cookie).await?;
    assert_eq!(
        inventory(&bare)?["items"][0]["identity"]["connection_target_id"],
        json!(device)
    );

    // Revocation removes the row's connection-target identity again.
    sqlx::query("DELETE FROM rbac_policy WHERE name=$1")
        .bind(&policy)
        .execute(&pool)
        .await?;
    bump_policy_version(&state).await?;
    let revoked = page(&app, &path, &cookie).await?;
    let revoked_group = inventory(&revoked)?;
    assert_eq!(revoked_group["total"], 1);
    assert_eq!(ids(&revoked)?, vec![device.to_string()]);
    assert_eq!(
        revoked_group["items"][0]["identity"]["connection_target_id"],
        Value::Null
    );
    Ok(())
}
