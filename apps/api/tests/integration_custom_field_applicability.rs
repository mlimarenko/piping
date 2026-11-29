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
async fn incoming_site_scope_controls_required_values_and_preserves_hidden_data()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = unique_suffix();
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("write-{suffix}"))
            .fetch_one(&pool)
            .await?;
    let ct: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='site'",
    )
    .fetch_one(&pool)
    .await?;
    let number = format!("required_{suffix}");
    let secret = format!("credential_{suffix}");
    for (name, field_type, required, is_secret) in [
        (&number, "integer", true, false),
        (&secret, "text", false, true),
    ] {
        let field_id: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,required,is_secret) VALUES ($1,$2,$3,$4) RETURNING id")
            .bind(name).bind(field_type).bind(required).bind(is_secret).fetch_one(&pool).await?;
        sqlx::query(
            "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
        )
        .bind(field_id)
        .bind(ct)
        .execute(&pool)
        .await?;
        sqlx::query("INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)")
            .bind(field_id).bind(site_type).execute(&pool).await?;
    }
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let name = format!("write-site-{suffix}");
    for (subject, expected) in [
        (json!({"content_type":"dcim.site"}), 0),
        (
            json!({"content_type":"dcim.site","site_type_id":site_type}),
            2,
        ),
    ] {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("subject", &subject.to_string())
            .append_pair("search", &suffix)
            .append_pair("limit", "1")
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/custom-fields?{query}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let page: Value = serde_json::from_slice(&body)?;
        assert_eq!(page["total"], expected);
        assert_eq!(
            page["items"].as_array().ok_or("definitions")?.len(),
            usize::from(expected > 0)
        );
    }
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&json!({"name":name}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let created: Value = serde_json::from_slice(&body)?;
    assert!(created["custom_fields"].get(&number).is_none());
    let id = Uuid::parse_str(created["id"].as_str().ok_or("id")?)?;
    let path = format!("/api/v1/inventory/sites/{id}");
    let (status, _) = request(
        &app,
        "PUT",
        &path,
        Some(&json!({"name":name,"site_type_id":site_type}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert!(
        status.is_client_error(),
        "Newly applicable required fields must be checked even without custom_fields"
    );
    let current_type: Option<Uuid> =
        sqlx::query_scalar("SELECT site_type_id FROM dcim_site WHERE id=$1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(current_type, None);
    let (status, _) = request(
        &app,
        "PUT",
        &path,
        Some(
            &json!({"name":name,"custom_fields":{&number:7,&secret:"synthetic-scope-value"}})
                .to_string(),
        ),
        Some(&cookie),
    )
    .await?;
    assert!(
        status.is_client_error(),
        "An explicit out-of-scope value must not produce secret intents"
    );
    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(
            &json!({"name":name,"site_type_id":site_type,"custom_fields":{&number:7}}).to_string(),
        ),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&body)?["custom_fields"][&number],
        7
    );
    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(&json!({"name":name,"site_type_id":null,"custom_fields":{}}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_slice::<Value>(&body)?["custom_fields"]
            .get(&number)
            .is_none()
    );
    let raw: Value = sqlx::query_scalar("SELECT custom_field_data FROM dcim_site WHERE id=$1")
        .bind(id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(raw[&number], 7);
    assert!(raw.get(&secret).is_none());
    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(&json!({"name":name,"site_type_id":site_type}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let restored: Value = serde_json::from_slice(&body)?;
    assert_eq!(restored["custom_fields"][&number], 7);
    assert_eq!(restored["custom_fields"][&secret], Value::Null);
    for present in [true, false] {
        let (status, _) = request(
            &app,
            "GET",
            &format!("/api/v1/inventory/sites?cf_{secret}__present={present}"),
            None,
            Some(&cookie),
        )
        .await?;
        assert!(
            status.is_client_error(),
            "Secret presence must not become a count oracle"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn selector_definition_round_trip_and_atomic_rejection()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let suffix = unique_suffix();
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("selector-{suffix}"))
            .fetch_one(&state.db_pool)
            .await?;
    let pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let body = json!({"name":format!("selector_{suffix}"),"label":"Selector","field_type":"integer","applicability":{"site_type_ids":[site_type]}});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/custom-fields",
        Some(&body.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let created: Value = serde_json::from_slice(&body)?;
    let id = created["id"].as_str().ok_or("id")?;
    assert_eq!(
        created["applicability"]["site_type_ids"],
        json!([site_type])
    );
    let path = format!("/api/v1/custom-fields/{id}");
    let (status, _) = request(
        &app,
        "PATCH",
        &path,
        Some(&json!({"applicability":{"site_type_ids":[Uuid::now_v7()]}}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let after: Value = serde_json::from_slice(&body)?;
    assert_eq!(after["applicability"]["site_type_ids"], json!([site_type]));
    let (status, body) = request(
        &app,
        "PATCH",
        &path,
        Some(&json!({"applicability":{"site_type_ids":[]}}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let cleared: Value = serde_json::from_slice(&body)?;
    assert_eq!(cleared["applicability"]["site_type_ids"], json!([]));
    let _ = request(&app, "DELETE", &path, None, Some(&cookie)).await?;
    sqlx::query("DELETE FROM dcim_sitetype WHERE id=$1")
        .bind(site_type)
        .execute(&pool)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_read_hides_inapplicable_value_without_deleting_it()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = unique_suffix();
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("read-{suffix}"))
            .fetch_one(&pool)
            .await?;
    let ct: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label='dcim' AND model='site'",
    )
    .fetch_one(&pool)
    .await?;
    let field_name = format!("read_{suffix}");
    let field_id: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type) VALUES ($1,'integer') RETURNING id",
    )
    .bind(&field_name)
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)",
    )
    .bind(field_id)
    .bind(ct)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)",
    )
    .bind(field_id)
    .bind(site_type)
    .execute(&pool)
    .await?;
    let site: Uuid = sqlx::query_scalar("INSERT INTO dcim_site(name,slug,status,facility,description,physical_address,shipping_address,comments,custom_field_data,site_type_id) VALUES ($1,$1,'active','','','','','',jsonb_build_object($2::text,42),$3) RETURNING id").bind(format!("read-{suffix}")).bind(&field_name).bind(site_type).fetch_one(&pool).await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;
    let path = format!("/api/v1/inventory/sites/{site}");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let visible: Value = serde_json::from_slice(&body)?;
    assert_eq!(visible["custom_fields"][&field_name], 42);
    let filter_path = format!("/api/v1/inventory/sites?cf_{field_name}__exact=42&limit=1");
    let (status, body) = request(&app, "GET", &filter_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["id"], site.to_string());
    sqlx::query("UPDATE dcim_site SET site_type_id=NULL WHERE id=$1")
        .bind(site)
        .execute(&pool)
        .await?;
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let hidden: Value = serde_json::from_slice(&body)?;
    assert!(hidden["custom_fields"].get(&field_name).is_none());
    let raw: Value = sqlx::query_scalar("SELECT custom_field_data FROM dcim_site WHERE id=$1")
        .bind(site)
        .fetch_one(&pool)
        .await?;
    assert_eq!(raw[&field_name], 42);
    let (status, body) = request(&app, "GET", &filter_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["total"], 0);
    assert_eq!(page["items"], json!([]));
    sqlx::query("UPDATE dcim_site SET custom_field_data=jsonb_build_object($2::text,'untyped'::text) WHERE id=$1")
        .bind(site).bind(&field_name).execute(&pool).await?;
    let (status, body) = request(&app, "GET", &filter_path, None, Some(&cookie)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "An inapplicable value must not reach the numeric cast"
    );
    assert_eq!(serde_json::from_slice::<Value>(&body)?["total"], 0);
    Ok(())
}
