mod common;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
};
use serde_json::{Value, json};

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn every_advertised_builtin_ordering_field_is_accepted_by_its_list()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let name = format!("metadata_scalar_{}", common::unique_suffix());
    common::seed_device(&state.db_pool, &name).await?;
    let field: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type) VALUES ($1,'integer') RETURNING id",
    )
    .bind(&name)
    .fetch_one(&state.db_pool)
    .await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'")
        .bind(field).execute(&state.db_pool).await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    for (context, endpoint) in [
        ("dcim.site", "sites"),
        ("dcim.sitetype", "site_types"),
        ("dcim.devicerole", "device_roles"),
        ("dcim.devicetype", "device_types"),
        ("dcim.device", "devices"),
        ("virtualization.virtualmachine", "virtual_machines"),
    ] {
        let path = format!("/api/v1/inventory/list-fields?context={context}");
        let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
        assert_eq!(status, StatusCode::OK, "metadata: {context}");
        let metadata: Value = serde_json::from_slice(&body)?;
        assert_eq!(metadata["context"], context);
        let fields = metadata["fields"].as_array().ok_or("fields")?;
        assert!(!fields.is_empty(), "metadata: {context}");
        for field in fields {
            let key = field["field"].as_str().ok_or("field")?;
            if field["sortable"] != true || key.starts_with("cf_") {
                continue;
            }
            for direction in ["asc", "desc"] {
                let ordering = json!([{"field": key, "direction": direction}]);
                let query = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("limit", "1")
                    .append_pair("ordering", &ordering.to_string())
                    .finish();
                let path = format!("/api/v1/inventory/{endpoint}?{query}");
                let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
                assert_eq!(status, StatusCode::OK, "{context}: {key} {direction}");
                let page: Value = serde_json::from_slice(&body)?;
                assert!(page["items"].is_array(), "{context}: {key} {direction}");
                assert!(page["total"].as_u64().is_some());
            }
        }
        let path = format!("/api/v1/inventory/{endpoint}?sort=name&order=asc");
        let (status, _) = request(&app, "GET", &path, None, Some(&cookie)).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "legacy ordering: {context}"
        );
    }
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let metadata: Value = serde_json::from_slice(&body)?;
    let key = format!("cf_{name}");
    let field = metadata["fields"]
        .as_array()
        .ok_or("fields")?
        .iter()
        .find(|field| field["field"] == key)
        .ok_or("visible scalar descriptor")?;
    assert_eq!(field["sortable"], true);
    assert_eq!(field["filterable"], false);
    Ok(())
}
