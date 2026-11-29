mod common;

use piping_inventory_domain::access_control::domain::VisibilityPredicate;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::connection_target_repository::{
    ConnectionTargetFacets, ConnectionTargetFilters, ConnectionTargetRepository, SqlxConnectionTargetRepository, CONNECTION_TARGET_COLUMNS,
};
use piping_inventory_domain::shared::list_query::{parse_ordering, resolve_list_ordering};
use serde_json::json;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ordering_rejects_host_fields_scoped_only_to_a_denied_site()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use axum::http::StatusCode;
    use common::{
        TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie,
        request, request_with_auth,
    };
    use serde_json::Value;
    use uuid::Uuid;

    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (host, _) = common::seed_device(&pool, &format!("site-scope-{suffix}")).await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(host)
        .fetch_one(&pool)
        .await?;
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("site-scope-{suffix}"))
            .fetch_one(&pool)
            .await?;
    sqlx::query("UPDATE dcim_site SET site_type_id=$2 WHERE id=$1")
        .bind(site)
        .bind(site_type)
        .execute(&pool)
        .await?;
    let scoped = format!("scoped_{suffix}");
    let unscoped = format!("unscoped_{suffix}");
    for name in [&scoped, &unscoped] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO custom_field(name,field_type) VALUES ($1,'text') RETURNING id",
        )
        .bind(name)
        .fetch_one(&pool)
        .await?;
        sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'").bind(id).execute(&pool).await?;
        if name == &scoped {
            sqlx::query("INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)").bind(id).bind(site_type).execute(&pool).await?;
        }
    }
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let body = json!({"name":format!("site-scope-{suffix}"),"scopes":[{"action":"read","resource_type":"connection_target"},{"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{host}")}]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&body.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"].as_str().ok_or("token")?;
    let ordering = json!([{"field":format!("cf_{scoped}"),"direction":"asc"},{"field":format!("cf_{unscoped}"),"direction":"asc"}]).to_string();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("context", "connections")
        .append_pair("projection", "ordering")
        .append_pair("ordering", &ordering)
        .finish();
    let (status, body) = request_with_auth(
        &app,
        "GET",
        &format!("/api/v1/inventory/list-fields?{query}"),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        result["ordering"].as_array().ok_or("ordering")?.len(),
        1,
        "{result}"
    );
    assert_eq!(result["ordering"][0]["field"], format!("cf_{unscoped}"));
    let (status, body) = request_with_auth(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let full: Value = serde_json::from_slice(&body)?;
    let fields = full["fields"].as_array().ok_or("fields")?;
    assert!(
        !fields
            .iter()
            .any(|field| field["field"] == format!("cf_{scoped}"))
    );
    assert!(
        fields
            .iter()
            .any(|field| field["field"] == format!("cf_{unscoped}"))
    );
    let strict = url::form_urlencoded::Serializer::new(String::new())
        .append_pair(
            "ordering",
            &json!([{"field":format!("cf_{scoped}"),"direction":"asc"}]).to_string(),
        )
        .finish();
    let (status, _) = request_with_auth(
        &app,
        "GET",
        &format!("/api/v1/connections/targets?{strict}"),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = json!({"name":format!("site-allowed-{suffix}"),"scopes":[{"action":"read","resource_type":"connection_target"},{"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{host}")},{"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{site}")}]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&body.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"].as_str().ok_or("token")?;
    let (status, body) = request_with_auth(
        &app,
        "GET",
        &format!("/api/v1/inventory/list-fields?{query}"),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(result["ordering"].as_array().ok_or("ordering")?.len(), 2);
    let (status, _) = request_with_auth(
        &app,
        "GET",
        &format!("/api/v1/connections/targets?{strict}"),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn ordering_rejects_hidden_host_fields()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use axum::http::StatusCode;
    use common::{
        TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie,
        request,
    };
    use serde_json::Value;
    use uuid::Uuid;

    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    common::seed_device(&pool, &format!("hidden-host-{suffix}")).await?;
    let name = format!("hidden_host_{suffix}");
    let id: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,ui_visible) VALUES ($1,'text','hidden') RETURNING id").bind(&name).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'").bind(id).execute(&pool).await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let field = format!("cf_{name}");
    let ordering = json!([{"field":field,"direction":"asc"}]).to_string();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("context", "connections")
        .append_pair("projection", "ordering")
        .append_pair("ordering", &ordering)
        .finish();
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/inventory/list-fields?{query}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert_eq!(result["ordering"], json!([]), "{result}");
    assert_eq!(result["fields"], json!([]));
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let result: Value = serde_json::from_slice(&body)?;
    assert!(
        !result["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == field)
    );
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("ordering", &ordering)
        .finish();
    let (status, _) = request(
        &app,
        "GET",
        &format!("/api/v1/connections/targets?{query}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_target_ordering_applies_inventory_permissions_and_scope_before_cast()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use axum::http::StatusCode;
    use common::{
        TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie,
        request, request_with_auth,
    };
    use serde_json::Value;
    use uuid::Uuid;
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let prefix = format!("typed-target-{}", common::unique_suffix());
    let (a, _) = common::seed_device(&pool, &prefix).await?;
    let (b, _) = common::seed_device(&pool, &prefix).await?;
    let (c, _) = common::seed_device(&pool, &prefix).await?;
    let role: Uuid = sqlx::query_scalar("SELECT role_id FROM dcim_device WHERE id=$1")
        .bind(a)
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET role_id=$2 WHERE id=$1")
        .bind(b)
        .bind(role)
        .execute(&pool)
        .await?;
    let name = format!("rank_{}", common::unique_suffix());
    let definition: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type) VALUES ($1,'integer') RETURNING id",
    )
    .bind(&name)
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'")
        .bind(definition).execute(&pool).await?;
    sqlx::query("INSERT INTO custom_field_device_role_selector(custom_field_id,device_role_id) VALUES ($1,$2)")
        .bind(definition).bind(role).execute(&pool).await?;
    for (id, value) in [(a, json!(10)), (b, json!(2)), (c, json!("invalid integer"))] {
        sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
            .bind(id)
            .bind(json!({&name:value}))
            .execute(&pool)
            .await?;
    }
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let field = format!("cf_{name}");
    let secret_name = format!("secret_{}", common::unique_suffix());
    let secret_id: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type,is_secret) VALUES ($1,'text',true) RETURNING id",
    )
    .bind(&secret_name)
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'")
        .bind(secret_id).execute(&pool).await?;
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("search", &prefix)
        .append_pair("limit", "1")
        .append_pair(
            "ordering",
            &json!([{"field":field,"direction":"asc"}]).to_string(),
        )
        .finish();
    let path = format!("/api/v1/connections/targets?{query}");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"][0]["id"], b.to_string());
    let token_body = json!({"name":format!("typed-{prefix}"),"scopes":[
        {"action":"read","resource_type":"connection_target"},
        {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{a}")}
    ]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&token_body.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"].as_str().ok_or("token")?;
    let (status, body) = request_with_auth(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let metadata: Value = serde_json::from_slice(&body)?;
    assert!(
        metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == field)
    );
    let (status, body) = request_with_auth(&app, "GET", &path, None, None, Some(token)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 3);
    assert_eq!(page["items"][0]["id"], a.to_string());
    sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
        .bind(b)
        .bind(json!({&name:"invalid hidden integer"}))
        .execute(&pool)
        .await?;
    let (status, body) = request_with_auth(&app, "GET", &path, None, None, Some(token)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "Hidden invalid numeric value must never be cast"
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?["items"][0]["id"],
        a.to_string()
    );
    let token_body = json!({"name":format!("builtin-{prefix}"),"scopes":[{"action":"read","resource_type":"connection_target"}]});
    let (_, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&token_body.to_string()),
        Some(&cookie),
    )
    .await?;
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"].as_str().ok_or("token")?;
    let (status, _) = request_with_auth(&app, "GET", &path, None, None, Some(token)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = request_with_auth(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let metadata: Value = serde_json::from_slice(&body)?;
    assert!(
        !metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == field)
    );
    let requested = json!([
        {"field":"name","direction":"asc"},
        {"field":field,"direction":"desc"},
        {"field":"site.name","direction":"asc"},
        {"field":format!("cf_{secret_name}"),"direction":"asc"},
        {"field":"cf_not_a_real_field","direction":"asc"}
    ]);
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("context", "connections")
        .append_pair("projection", "ordering")
        .append_pair("ordering", &requested.to_string())
        .finish();
    let projection_path = format!("/api/v1/inventory/list-fields?{query}");
    let (status, body) = request(&app, "GET", &projection_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let projected: Value = serde_json::from_slice(&body)?;
    let fields = projected["fields"].as_array().ok_or("fields")?;
    assert!(fields.iter().any(|item| item["field"] == "name"));
    assert!(fields.iter().any(|item| item["field"] == field));
    assert!(
        !fields
            .iter()
            .any(|item| item["field"] == "cf_not_a_real_field")
    );
    assert!(
        !fields
            .iter()
            .any(|item| item["field"] == format!("cf_{secret_name}"))
    );
    assert_eq!(
        fields.len(),
        projected["ordering"].as_array().ok_or("ordering")?.len()
    );
    if let Some(site) = fields.iter().find(|item| item["field"] == "site.name") {
        assert_eq!(site["origin"]["relation"], "site");
    }
    let (status, body) =
        request_with_auth(&app, "GET", &projection_path, None, None, Some(token)).await?;
    assert_eq!(status, StatusCode::OK);
    let denied: Value = serde_json::from_slice(&body)?;
    assert!(
        !denied["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == field || item["field"] == "site.name")
    );
    assert_eq!(denied["ordering"].as_array().ok_or("ordering")?.len(), 1);
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections&projection=ordering&ordering=%5B%5D",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let empty: Value = serde_json::from_slice(&body)?;
    assert_eq!(empty["ordering"], json!([]));
    assert_eq!(empty["fields"], json!([]));
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections&projection=ordering",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let default: Value = serde_json::from_slice(&body)?;
    assert_eq!(default["ordering"][0]["field"], "name");
    assert_eq!(default["fields"].as_array().ok_or("fields")?.len(), 1);
    let denied_token_body = json!({"name":format!("no-target-{prefix}"),"scopes":[{"action":"read","resource_type":"inventory"}]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&denied_token_body.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let denied_token: Value = serde_json::from_slice(&body)?;
    let denied_token = denied_token["token_value"].as_str().ok_or("denied token")?;
    let (status, _) = request_with_auth(
        &app,
        "GET",
        &projection_path,
        None,
        None,
        Some(denied_token),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=dcim.site&projection=ordering",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL"]
async fn facets_visibility_and_multi_key_order_precede_pagination()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = common::build_test_db_pool().await?;
    let prefix = format!("ordered{}", common::unique_suffix());
    let (a, _) = common::seed_device(&pool, &prefix).await?;
    let (b, _) = common::seed_device(&pool, &prefix).await?;
    let (c, _) = common::seed_device(&pool, &prefix).await?;
    for (id, number) in [(a, 2), (b, 10), (c, 1)] {
        sqlx::query("UPDATE dcim_device SET name=$2 WHERE id=$1")
            .bind(id)
            .bind(format!("{prefix}-{number}"))
            .execute(&pool)
            .await?;
    }
    let facets = ConnectionTargetFacets::parse(Some(&json!({
        "hostName": [format!("{prefix}-2"), format!("{prefix}-10")],
        "status": ["active", "planned"], "addressState": ["missing_address"], "targetKind": ["device"]
    }).to_string()))?;
    let mut filters = ConnectionTargetFilters {
        facets,
        ordering: Some(resolve_list_ordering(
            &parse_ordering(Some(r#"[{"field":"name","direction":"asc"}]"#))?.unwrap(),
            CONNECTION_TARGET_COLUMNS,
            &[],
        )?),
        ..Default::default()
    };
    let repository = SqlxConnectionTargetRepository::new(pool.clone());
    let (first, total) = repository.list(1, 0, filters.clone()).await?;
    assert_eq!(total, 2);
    assert_eq!(first[0].id, a);
    let (second, total) = repository.list(1, 1, filters.clone()).await?;
    assert_eq!(total, 2);
    assert_eq!(second[0].id, b);
    let role: uuid::Uuid = sqlx::query_scalar("SELECT role_id FROM dcim_device WHERE id=$1")
        .bind(b)
        .fetch_one(&pool)
        .await?;
    filters.ordering = Some(resolve_list_ordering(
        &parse_ordering(Some(
            &json!([
                {"field":"role","direction":"asc","category_value_ids":[role]},
                {"field":"name","direction":"asc"}
            ])
            .to_string(),
        ))?
        .unwrap(),
        CONNECTION_TARGET_COLUMNS,
        &[],
    )?);
    let (ranked, _) = repository.list(1, 0, filters.clone()).await?;
    assert_eq!(ranked[0].id, b);
    filters.visibility = Some(VisibilityPredicate::Never);
    let (hidden, total) = repository.list(1, 0, filters).await?;
    assert!(hidden.is_empty());
    assert_eq!(total, 0);
    assert!(
        ConnectionTargetFacets::parse(Some(r#"{"custom_fields.secret":["private"]}"#)).is_err()
    );
    Ok(())
}
