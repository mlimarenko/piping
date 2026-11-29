mod common;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};
use serde_json::{Value, json};

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn sites_order_and_filter_by_site_type()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let suffix = unique_suffix();
    let mut ids = Vec::new();
    for number in [10, 2, 1] {
        let name = format!("type{number}-{suffix}");
        let (status, body) = request(
            &app,
            "POST",
            "/api/v1/inventory/site_types",
            Some(&json!({"name":name,"slug":name}).to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let site_type: Value = serde_json::from_slice(&body)?;
        let id = site_type["id"].as_str().ok_or("site type id")?.to_owned();
        let site_name = format!("type-order-{suffix}-{number}");
        let (status, body) = request(
            &app,
            "POST",
            "/api/v1/inventory/sites",
            Some(&json!({"name":site_name,"site_type_id":id}).to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
        ids.push(id);
    }
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=dcim.site",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let metadata: Value = serde_json::from_slice(&body)?;
    let field = metadata["fields"]
        .as_array()
        .ok_or("fields")?
        .iter()
        .find(|field| field["field"] == "site_type")
        .ok_or("site_type metadata")?;
    assert_eq!(field["category_entity"], "Site Types");
    assert_eq!(field["sortable"], true);
    assert_eq!(field["filterable"], true);
    for (priority, expected) in [
        (false, vec![&ids[2], &ids[1], &ids[0]]),
        (true, vec![&ids[0], &ids[2], &ids[1]]),
    ] {
        let ordering = if priority {
            json!([{"field":"site_type","direction":"asc","category_value_ids":[ids[0]]}])
        } else {
            json!([{"field":"site_type","direction":"asc"}])
        };
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("search", &format!("type-order-{suffix}"))
            .append_pair("ordering", &ordering.to_string())
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/sites?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let page: Value = serde_json::from_slice(&body)?;
        let actual: Vec<_> = page["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .map(|item| item["site_type_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            actual,
            expected.iter().map(|id| id.as_str()).collect::<Vec<_>>()
        );
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("search", &format!("type-order-{suffix}"))
        .append_pair("site_type_id", &format!("{},{}", ids[0], ids[2]))
        .finish();
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/inventory/sites?{query}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 2);
    let filtered: Vec<_> = page["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .map(|item| item["site_type_id"].as_str().unwrap())
        .collect();
    assert!(filtered.contains(&ids[0].as_str()));
    assert!(filtered.contains(&ids[2].as_str()));
    assert_eq!(filtered.len(), 2);
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/inventory/sites?{query}&offset=20"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"], json!([]));
    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/inventory/sites?site_type_id=invalid",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_type_crud_relation_and_delete_guard()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let content_type_id: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='sitetype'",
    )
    .fetch_one(&state.db_pool)
    .await?;
    let pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let suffix = unique_suffix();
    let number_key = format!("number_{suffix}");
    let secret_key = format!("secret_{suffix}");
    for (key, field_type, is_secret) in
        [(&number_key, "integer", false), (&secret_key, "text", true)]
    {
        let (status, body) = request(&app, "POST", "/api/v1/custom-fields", Some(&json!({"name":key,"label":key,"field_type":field_type,"is_secret":is_secret,"object_types":[content_type_id]}).to_string()), Some(&cookie)).await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
    let name = format!("site-type-{}", unique_suffix());
    let (denied, _) = request(&app, "GET", "/api/v1/inventory/site_types", None, None).await?;
    assert!(denied == StatusCode::UNAUTHORIZED || denied == StatusCode::FORBIDDEN);
    let (invalid, _) = request(&app, "POST", "/api/v1/inventory/site_types", Some(&json!({"name":name,"slug":name,"custom_fields":{(number_key.clone()):"not-an-integer"}}).to_string()), Some(&cookie)).await?;
    assert_eq!(invalid, StatusCode::BAD_REQUEST);
    let (status, body) = request(&app, "POST", "/api/v1/inventory/site_types", Some(&json!({"name":name,"slug":name,"description":"kept","custom_fields":{(number_key.clone()):42, (secret_key.clone()):"private-value"}}).to_string()), Some(&cookie)).await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let created: Value = serde_json::from_slice(&body)?;
    let id = created["id"].as_str().ok_or("id")?;
    assert_eq!(created["custom_fields"][&number_key], 42);
    assert_eq!(created["custom_fields"][&secret_key], "****");
    let (status, body) = request(&app, "GET", &path_for_site_type(id), None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let fetched: Value = serde_json::from_slice(&body)?;
    assert_eq!(fetched["custom_fields"][&secret_key], "****");
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/site_types",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let types: Value = serde_json::from_slice(&body)?;
    assert!(
        types["items"]
            .as_array()
            .ok_or("site types list")?
            .iter()
            .any(|item| item["id"] == id)
    );
    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM dcim_sitetype WHERE id=$1")
            .bind(uuid::Uuid::parse_str(id)?)
            .fetch_one(&pool)
            .await?;
    assert!(stored.get(&secret_key).is_none());
    let field_id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM custom_field WHERE name=$1")
        .bind(&number_key)
        .fetch_one(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO custom_field_site_type_selector(custom_field_id, site_type_id) VALUES ($1,$2)",
    )
    .bind(field_id)
    .bind(uuid::Uuid::parse_str(id)?)
    .execute(&pool)
    .await?;
    let (status, _) = request(&app, "DELETE", &path_for_site_type(id), None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    sqlx::query("DELETE FROM custom_field_site_type_selector WHERE custom_field_id=$1")
        .bind(field_id)
        .execute(&pool)
        .await?;
    let path = format!("/api/v1/inventory/site_types/{id}");
    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(&json!({"name":"renamed"}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let updated: Value = serde_json::from_slice(&body)?;
    assert_eq!(updated["slug"], name);
    assert_eq!(updated["description"], "kept");
    assert_eq!(updated["custom_fields"][&number_key], 42);
    assert_eq!(updated["custom_fields"][&secret_key], "****");
    let site_name = format!("site-{}", unique_suffix());
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&json!({"name":site_name,"site_type_id":id}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let site: Value = serde_json::from_slice(&body)?;
    assert_eq!(site["site_type_id"], id);
    assert_eq!(site["site_type_name"], "renamed");
    let site_path = format!(
        "/api/v1/inventory/sites/{}",
        site["id"].as_str().ok_or("site id")?
    );
    let (status, body) = request(&app, "GET", &site_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let fetched_site: Value = serde_json::from_slice(&body)?;
    assert_eq!(fetched_site["site_type_name"], "renamed");
    let (status, body) =
        request(&app, "GET", "/api/v1/inventory/sites", None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let page: Value = serde_json::from_slice(&body)?;
    assert!(
        page["items"]
            .as_array()
            .ok_or("site list")?
            .iter()
            .any(|item| item["id"] == site["id"] && item["site_type_name"] == "renamed")
    );
    let (status, _) = request(&app, "DELETE", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = request(
        &app,
        "PUT",
        &site_path,
        Some(&json!({"name":site_name}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let updated_site: Value = serde_json::from_slice(&body)?;
    assert_eq!(updated_site["site_type_id"], id);
    let (status, body) = request(
        &app,
        "PUT",
        &site_path,
        Some(&json!({"name":site_name,"site_type_id":null}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let updated_site: Value = serde_json::from_slice(&body)?;
    assert!(updated_site["site_type_id"].is_null());
    let (status, _) = request(&app, "DELETE", &site_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(&app, "DELETE", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    Ok(())
}

fn path_for_site_type(id: &str) -> String {
    format!("/api/v1/inventory/site_types/{id}")
}
