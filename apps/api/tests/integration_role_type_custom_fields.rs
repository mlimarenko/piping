mod common;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    request_with_auth, unique_suffix,
};
use serde_json::{Value, json};
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connection_role_icon_is_a_declared_applicable_authorized_scalar_projection()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = unique_suffix();
    let (device, _) = common::seed_device(&pool, &format!("icon-{suffix}")).await?;
    let role: Uuid = sqlx::query_scalar("SELECT role_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE dcim_devicerole SET custom_field_data=$2 WHERE id=$1")
        .bind(role).bind(json!({"piping_icon":{"name":"router","data_url":"data:image/svg+xml;base64,YQ==","extra":"not-projected"},"unrelated":"not-projected"}))
        .execute(&pool).await?;
    let field: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,is_secret) VALUES ('piping_icon','json',false) ON CONFLICT (name) DO UPDATE SET field_type='json',is_secret=false RETURNING id")
        .fetch_one(&pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='devicerole' ON CONFLICT DO NOTHING")
        .bind(field).execute(&pool).await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let path = format!("/api/v1/connections/targets?search=icon-{suffix}");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body)?;
    let target = response["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .find(|item| item["id"] == device.to_string())
        .ok_or("target")?;
    assert_eq!(
        target["role_icon"],
        json!({"name":"router","data_url":null})
    );
    assert!(target.get("role_custom_fields").is_none());
    let token_body = json!({"name":format!("icon-{suffix}"),"scopes":[{"action":"read","resource_type":"connection_target"}]});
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
    let (status, body) = request_with_auth(
        &app,
        "GET",
        &path,
        None,
        None,
        token["token_value"].as_str(),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body)?;
    let target = response["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .find(|item| item["id"] == device.to_string())
        .ok_or("target")?;
    assert_eq!(target["role_icon"], Value::Null);
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("icon-{suffix}"))
            .fetch_one(&pool)
            .await?;
    sqlx::query(
        "INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)",
    )
    .bind(field)
    .bind(site_type)
    .execute(&pool)
    .await?;
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body)?;
    let target = response["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .find(|item| item["id"] == device.to_string())
        .ok_or("target")?;
    assert_eq!(target["role_icon"], Value::Null);
    sqlx::query("DELETE FROM custom_field_site_type_selector WHERE custom_field_id=$1")
        .bind(field)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE custom_field SET field_type='text',is_secret=true WHERE id=$1")
        .bind(field)
        .execute(&pool)
        .await?;
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let response: Value = serde_json::from_slice(&body)?;
    let target = response["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .find(|item| item["id"] == device.to_string())
        .ok_or("target")?;
    assert_eq!(target["role_icon"], Value::Null);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn role_and_type_fields_validate_mask_preserve_and_deny_reveal()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = unique_suffix();
    let manufacturer = Uuid::now_v7();
    sqlx::query("INSERT INTO dcim_manufacturer(id,name,slug,description,comments,custom_field_data) VALUES ($1,$2,$2,'','','{}')")
        .bind(manufacturer).bind(format!("cf-{suffix}")).execute(&pool).await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    for (model, endpoint, table) in [
        ("devicerole", "device_roles", "dcim_devicerole"),
        ("devicetype", "device_types", "dcim_devicetype"),
    ] {
        let ct: Uuid = sqlx::query_scalar(
            "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model=$1",
        )
        .bind(model)
        .fetch_one(&pool)
        .await?;
        let integer = format!("number_{model}_{suffix}");
        let secret = format!("secret_{model}_{suffix}");
        let restricted = format!("restricted_{model}_{suffix}");
        for (name, kind, is_secret) in [
            (&integer, "integer", false),
            (&secret, "text", true),
            (&restricted, "integer", false),
        ] {
            let definition = json!({"name": name, "label": name, "field_type": kind, "is_secret": is_secret, "object_types": [ct]});
            let (status, bytes) = request(
                &app,
                "POST",
                "/api/v1/custom-fields",
                Some(&definition.to_string()),
                Some(&cookie),
            )
            .await?;
            assert_eq!(
                status,
                StatusCode::CREATED,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            let field: Value = serde_json::from_slice(&bytes)?;
            let field = Uuid::parse_str(field["id"].as_str().ok_or("field id")?)?;
            if name == &restricted {
                let site_type: Uuid = sqlx::query_scalar(
                    "INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id",
                )
                .bind(format!("scope-{model}-{suffix}"))
                .fetch_one(&pool)
                .await?;
                sqlx::query("INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)").bind(field).bind(site_type).execute(&pool).await?;
            }
        }
        let mut body = if model == "devicerole" {
            json!({"name":format!("role-{suffix}")})
        } else {
            json!({"manufacturer_id":manufacturer,"model":format!("model-{suffix}"),"slug":format!("type-{suffix}")})
        };
        let path = format!("/api/v1/inventory/{endpoint}");
        for (key, value) in [(&integer, json!("invalid")), (&restricted, json!(7))] {
            body["custom_fields"] = json!({(key): value, (&secret): "must-not-persist"});
            let (status, _) =
                request(&app, "POST", &path, Some(&body.to_string()), Some(&cookie)).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        let count: i64 = if model == "devicerole" {
            sqlx::query_scalar("SELECT count(*) FROM dcim_devicerole WHERE name=$1")
                .bind(format!("role-{suffix}"))
                .fetch_one(&pool)
                .await?
        } else {
            sqlx::query_scalar("SELECT count(*) FROM dcim_devicetype WHERE model=$1")
                .bind(format!("model-{suffix}"))
                .fetch_one(&pool)
                .await?
        };
        assert_eq!(count, 0);
        body["custom_fields"] = json!({(&integer): 42, (&secret): "synthetic-secret"});
        let (status, bytes) =
            request(&app, "POST", &path, Some(&body.to_string()), Some(&cookie)).await?;
        assert_eq!(
            status,
            StatusCode::CREATED,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let row: Value = serde_json::from_slice(&bytes)?;
        let id = row["id"].as_str().ok_or("id")?;
        assert_eq!(row["custom_fields"][&integer], 42);
        assert_eq!(row["custom_fields"][&secret], "****");
        let item_path = format!("{path}/{id}");
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT custom_field_data FROM ");
        query
            .push(table)
            .push(" WHERE id=")
            .push_bind(Uuid::parse_str(id)?);
        let raw: Value = query.build_query_scalar().fetch_one(&pool).await?;
        assert!(raw.get(&secret).is_none());
        let bindings: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM secret_usage_binding WHERE consumer_id=$1 AND field_key=$2",
        )
        .bind(Uuid::parse_str(id)?)
        .bind(&secret)
        .fetch_one(&pool)
        .await?;
        assert_eq!(bindings, 1);
        for (key, value) in [
            (&integer, json!("invalid")),
            (&restricted, json!(7)),
            (&"unknown_field".to_string(), json!(1)),
        ] {
            body["custom_fields"] = json!({(key): value});
            let (status, _) = request(
                &app,
                "PUT",
                &item_path,
                Some(&body.to_string()),
                Some(&cookie),
            )
            .await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        body.as_object_mut()
            .ok_or("object")?
            .remove("custom_fields");
        let (status, _) = request(
            &app,
            "PUT",
            &item_path,
            Some(&body.to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let (status, bytes) = request(&app, "GET", &item_path, None, Some(&cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        let row: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(row["custom_fields"][&integer], 42);
        assert_eq!(row["custom_fields"][&secret], "****");
        let (status, bytes) = request(
            &app,
            "GET",
            &format!("{path}?search={suffix}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let page: Value = serde_json::from_slice(&bytes)?;
        let listed = page["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .find(|item| item["id"] == id)
            .ok_or("listed item")?;
        assert_eq!(listed["custom_fields"][&secret], "****");
        let token_body = json!({"name":Uuid::now_v7().to_string(),"scopes":[{"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{id}")}]});
        let (status, bytes) = request(
            &app,
            "POST",
            "/api/v1/user/settings/api-tokens",
            Some(&token_body.to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED);
        let token: Value = serde_json::from_slice(&bytes)?;
        let bearer = token["token_value"].as_str().ok_or("token")?;
        let (status, _) = request_with_auth(
            &app,
            "POST",
            &format!("{item_path}/custom-fields/reveal"),
            None,
            None,
            Some(bearer),
        )
        .await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    Ok(())
}
