mod common;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn role_ordering_uses_typed_values_and_guards_inapplicable_casts()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let settings = state.services.settings.clone();
    let suffix = unique_suffix();
    let number = format!("number_{suffix}");
    let hidden = format!("hidden_{suffix}");
    let decimal = format!("decimal_{suffix}");
    let date = format!("date_{suffix}");
    let ct: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='devicerole'",
    )
    .fetch_one(&pool)
    .await?;
    let mut hidden_id = Uuid::nil();
    for (name, field_type) in [
        (&number, "integer"),
        (&hidden, "integer"),
        (&decimal, "decimal"),
        (&date, "date"),
    ] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO custom_field(name,field_type,is_secret) VALUES ($1,$2,false) RETURNING id",
        )
        .bind(name)
        .bind(field_type)
        .fetch_one(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
        )
        .bind(id)
        .bind(ct)
        .execute(&pool)
        .await?;
        if name == &hidden {
            hidden_id = id;
        }
    }
    let secret = format!("secret_{suffix}");
    let secret_id: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type,is_secret) VALUES ($1,'text',true) RETURNING id",
    )
    .bind(&secret)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
    )
    .bind(secret_id)
    .bind(ct)
    .execute(&pool)
    .await?;
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("ordering-{suffix}"))
            .fetch_one(&pool)
            .await?;
    sqlx::query(
        "INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)",
    )
    .bind(hidden_id)
    .bind(site_type)
    .execute(&pool)
    .await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    for key in [format!("cf_{secret}"), format!("cf_missing_{suffix}")] {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "ordering",
                &json!([{"field":key,"direction":"asc"}]).to_string(),
            )
            .finish();
        let (status, _) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/device_roles?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert!(status.is_client_error());
    }
    for (name, value) in [
        ("item10", json!(10)),
        ("item2", json!(2)),
        ("item3", Value::Null),
    ] {
        let body = json!({"name": format!("ordering-{suffix}-{name}")});
        let (status, bytes) = request(
            &app,
            "POST",
            "/api/v1/inventory/device_roles",
            Some(&body.to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let role: Value = serde_json::from_slice(&bytes)?;
        let id = Uuid::parse_str(role["id"].as_str().ok_or("role id")?)?;
        sqlx::query("UPDATE dcim_devicerole SET custom_field_data=$2 WHERE id=$1")
            .bind(id)
            .bind(json!({&number:value,&hidden:"invalid integer",&decimal:match name { "item2" => json!(2.5), "item10" => json!(10.5), _ => Value::Null },&date:match name { "item2" => json!("2023-02-01"), "item10" => json!("2024-01-01"), _ => Value::Null }}))
            .execute(&pool)
            .await?;
    }
    for (field, direction, expected) in [
        (&number, "asc", vec!["item2", "item10", "item3"]),
        (&number, "desc", vec!["item10", "item2", "item3"]),
        (&decimal, "asc", vec!["item2", "item10", "item3"]),
        (&date, "asc", vec!["item2", "item10", "item3"]),
    ] {
        let ordering = json!([{"field":format!("cf_{field}"),"direction":direction}]);
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("search", &format!("ordering-{suffix}"))
            .append_pair("ordering", &ordering.to_string())
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/device_roles?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let page: Value = serde_json::from_slice(&body)?;
        let names = page["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .map(|item| item["name"].as_str().unwrap().rsplit('-').next().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(names, expected);
    }
    for ordering in [json!([{"field":"name","direction":"asc"}]), json!([])] {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("search", &format!("ordering-{suffix}"))
            .append_pair("ordering", &ordering.to_string())
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/device_roles?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let page: Value = serde_json::from_slice(&body)?;
        let items = page["items"].as_array().ok_or("items")?;
        if ordering.as_array().is_some_and(|keys| keys.is_empty()) {
            let ids: Vec<_> = items
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect();
            assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        } else {
            let names: Vec<_> = items
                .iter()
                .map(|item| item["name"].as_str().unwrap().rsplit('-').next().unwrap())
                .collect();
            assert_eq!(names, ["item2", "item3", "item10"]);
        }
    }
    let ordering = json!([{"field":format!("cf_{hidden}"),"direction":"asc"}]);
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("search", &format!("ordering-{suffix}"))
        .append_pair("offset", "100")
        .append_pair("ordering", &ordering.to_string())
        .finish();
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/inventory/device_roles?{query}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 3);
    let mut paged_ids = Vec::new();
    for offset in 0..3 {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("search", &format!("ordering-{suffix}"))
            .append_pair("limit", "1")
            .append_pair("offset", &offset.to_string())
            .append_pair("ordering", &ordering.to_string())
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/device_roles?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let page: Value = serde_json::from_slice(&body)?;
        paged_ids.push(page["items"][0]["id"].as_str().ok_or("id")?.to_owned());
    }
    assert!(paged_ids.windows(2).all(|pair| pair[0] < pair[1]));

    let user: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username=$1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&pool)
        .await?;
    let setting_key = "inventory.display.ordering";
    let previous_instance = settings.get_instance_default(setting_key).await?;
    let previous_user = settings.get_user_override(user, setting_key).await?;
    settings.delete_user_override(user, setting_key).await?;
    settings
        .upsert_instance_default(
            setting_key,
            json!({"contexts":{"dcim.devicerole":[{"field":"name","direction":"desc"}]}}),
            None,
        )
        .await?;
    for (user_order, expected) in [(None, "item10"), (Some("asc"), "item2")] {
        if let Some(direction) = user_order {
            settings.upsert_user_override(user, setting_key, json!({"contexts":{"dcim.devicerole":[{"field":"name","direction":direction}]}})).await?;
        }
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("search", &format!("ordering-{suffix}"))
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/device_roles?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let page: Value = serde_json::from_slice(&body)?;
        assert!(
            page["items"][0]["name"]
                .as_str()
                .ok_or("name")?
                .ends_with(expected)
        );
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("search", &format!("ordering-{suffix}"))
        .append_pair("ordering", "[]")
        .finish();
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/inventory/device_roles?{query}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let page: Value = serde_json::from_slice(&body)?;
    let ids: Vec<_> = page["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .map(|item| item["id"].as_str().unwrap())
        .collect();
    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    if let Some(value) = previous_user {
        settings
            .upsert_user_override(user, setting_key, value)
            .await?;
    } else {
        settings.delete_user_override(user, setting_key).await?;
    }
    if let Some(value) = previous_instance {
        settings
            .upsert_instance_default(setting_key, value, None)
            .await?;
    } else {
        settings.delete_instance_default(setting_key).await?;
    }

    let mut regions = Vec::new();
    for region_name in ["region2", "region10"] {
        let name = format!("{region_name}-{suffix}");
        let (status, body) = request(
            &app,
            "POST",
            "/api/v1/inventory/regions",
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
        let region: Value = serde_json::from_slice(&body)?;
        regions.push(region["id"].as_str().ok_or("region id")?.to_owned());
    }
    for (index, region) in regions.iter().enumerate() {
        let name = format!("ordered-site-{suffix}-{index}");
        let (status, body) = request(
            &app,
            "POST",
            "/api/v1/inventory/sites",
            Some(&json!({"name":name,"slug":name,"region_id":region}).to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&body)
        );
    }
    let ordering = json!([{"field":"region","direction":"asc","category_value_ids":[regions[1]]}]);
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("search", &format!("ordered-site-{suffix}"))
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
    assert_eq!(page["total"], 2);
    assert_eq!(page["items"][0]["region_id"], regions[1]);
    Ok(())
}
