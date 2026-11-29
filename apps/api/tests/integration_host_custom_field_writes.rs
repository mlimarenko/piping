mod common;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, build_test_app_state, login_and_get_cookie, request,
    unique_suffix,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn effective_host_scopes_preserve_values_and_reject_atomic_writes() -> TestResult {
    let state = build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = unique_suffix();
    let (a, _) = common::seed_device(&pool, &format!("host-a-{suffix}")).await?;
    let (b, _) = common::seed_device(&pool, &format!("host-b-{suffix}")).await?;
    let refs_a: (Uuid, Uuid, Uuid) =
        sqlx::query_as("SELECT site_id,role_id,device_type_id FROM dcim_device WHERE id=$1")
            .bind(a)
            .fetch_one(&pool)
            .await?;
    let refs_b: (Uuid, Uuid, Uuid) =
        sqlx::query_as("SELECT site_id,role_id,device_type_id FROM dcim_device WHERE id=$1")
            .bind(b)
            .fetch_one(&pool)
            .await?;
    let site_types: (Uuid, Uuid) = (
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("host-a-{suffix}"))
            .fetch_one(&pool)
            .await?,
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("host-b-{suffix}"))
            .fetch_one(&pool)
            .await?,
    );
    for (site, site_type) in [(refs_a.0, site_types.0), (refs_b.0, site_types.1)] {
        sqlx::query("UPDATE dcim_site SET site_type_id=$2 WHERE id=$1")
            .bind(site)
            .bind(site_type)
            .execute(&pool)
            .await?;
    }
    let vm = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,name,custom_field_data,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id) VALUES ($1,$2,'{}','active','','',0,0,'','default',$3,$4)")
        .bind(vm).bind(format!("host-vm-{suffix}")).bind(refs_a.0).bind(refs_a.1).execute(&pool).await?;
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login")?;

    for (kind, id, table, collection, model, app_label) in [
        ("device", a, "dcim_device", "devices", "device", "dcim"),
        (
            "vm",
            vm,
            "virtualization_virtualmachine",
            "virtual_machines",
            "virtualmachine",
            "virtualization",
        ),
    ] {
        let ct: Uuid = sqlx::query_scalar(
            "SELECT id FROM inventory_content_type WHERE app_label=$1 AND model=$2",
        )
        .bind(app_label)
        .bind(model)
        .fetch_one(&pool)
        .await?;
        let secret = format!("host_secret_{kind}_{suffix}");
        let unset_secret = format!("host_unset_{kind}_{suffix}");
        let public = format!("host_public_{kind}_{suffix}");
        for (field, field_type, is_secret) in [
            (&secret, "text", true),
            (&unset_secret, "text", true),
            (&public, "integer", false),
        ] {
            let field_id: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,required,is_secret) VALUES ($1,$2,false,$3) RETURNING id").bind(field).bind(field_type).bind(is_secret).fetch_one(&pool).await?;
            sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)").bind(field_id).bind(ct).execute(&pool).await?;
        }
        let path = format!("/api/v1/inventory/{collection}/{id}");
        let name = format!("host-{kind}-{suffix}");
        let mut base = json!({"name":name,"site_id":refs_a.0,"role_id":refs_a.1});
        if kind == "device" {
            base["device_type_id"] = json!(refs_a.2);
        }
        let mut initial = base.clone();
        initial["custom_fields"] = json!({(&public): 10, (&secret): "synthetic-initial"});
        let (status, _) = request(
            &app,
            "PUT",
            &path,
            Some(&initial.to_string()),
            Some(&cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);

        for (dimension, selector_table, selector_column, selector_a, selector_b, target) in [
            (
                "site_id",
                "custom_field_site_type_selector",
                "site_type_id",
                site_types.0,
                site_types.1,
                refs_b.0,
            ),
            (
                "role_id",
                "custom_field_device_role_selector",
                "device_role_id",
                refs_a.1,
                refs_b.1,
                refs_b.1,
            ),
            (
                "device_type_id",
                "custom_field_device_type_selector",
                "device_type_id",
                refs_a.2,
                refs_b.2,
                refs_b.2,
            ),
        ] {
            let old_field = format!("host_old_{kind}_{dimension}_{suffix}");
            let new_field = format!("host_new_{kind}_{dimension}_{suffix}");
            for (field, required, selector) in [
                (&old_field, false, selector_a),
                (&new_field, true, selector_b),
            ] {
                let field_id: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,required,is_secret) VALUES ($1,'integer',$2,false) RETURNING id").bind(field).bind(required).fetch_one(&pool).await?;
                sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) VALUES ($1,$2)").bind(field_id).bind(ct).execute(&pool).await?;
                let mut q = sqlx::QueryBuilder::<sqlx::Postgres>::new("INSERT INTO ");
                q.push(selector_table)
                    .push(" (custom_field_id,")
                    .push(selector_column)
                    .push(") VALUES (")
                    .push_bind(field_id)
                    .push(",")
                    .push_bind(selector)
                    .push(")");
                q.build().execute(&pool).await?;
            }
            if kind == "vm" && dimension == "device_type_id" {
                let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
                assert_eq!(status, StatusCode::OK);
                let row: Value = serde_json::from_slice(&body)?;
                assert!(row["custom_fields"].get(&old_field).is_none());
                assert!(row["custom_fields"].get(&new_field).is_none());
                assert_eq!(
                    request(&app, "PUT", &path, Some(&base.to_string()), Some(&cookie))
                        .await?
                        .0,
                    StatusCode::OK
                );
                continue;
            }
            if dimension == "role_id" || dimension == "device_type_id" {
                let owner_table = if dimension == "role_id" {
                    "dcim_devicerole"
                } else {
                    "dcim_devicetype"
                };
                let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("UPDATE ");
                query
                    .push(owner_table)
                    .push(" SET custom_field_data=")
                    .push_bind(json!({(&new_field): 22}))
                    .push(" WHERE id=")
                    .push_bind(target);
                query.build().execute(&pool).await?;
            }
            let mut set_old = base.clone();
            set_old["custom_fields"] = json!({(&old_field): 11});
            assert_eq!(
                request(
                    &app,
                    "PUT",
                    &path,
                    Some(&set_old.to_string()),
                    Some(&cookie)
                )
                .await?
                .0,
                StatusCode::OK
            );
            let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT to_jsonb(t) FROM ");
            query.push(table).push(" t WHERE id=").push_bind(id);
            let before: Value = query.build_query_scalar().fetch_one(&pool).await?;
            let mut changed = base.clone();
            changed[dimension] = json!(target);
            assert!(
                request(
                    &app,
                    "PUT",
                    &path,
                    Some(&changed.to_string()),
                    Some(&cookie)
                )
                .await?
                .0
                .is_client_error()
            );

            let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT to_jsonb(t) FROM ");
            query.push(table).push(" t WHERE id=").push_bind(id);
            let after_omission: Value = query.build_query_scalar().fetch_one(&pool).await?;
            assert!(before == after_omission, "omitted fields changed entity");
            let binding: (Uuid, Uuid, String) = sqlx::query_as("SELECT b.id,b.secret_id,s.encrypted_value FROM secret_usage_binding b JOIN secrets_store s ON s.secret_id=b.secret_id WHERE b.consumer_id=$1 AND b.field_key=$2").bind(id).bind(&secret).fetch_one(&pool).await?;
            for fields in [
                json!({(&secret): "synthetic-rotate", (&unset_secret): "synthetic-set", (&public): 99}),
                json!({(&secret): "synthetic-rotate", (&unset_secret): "synthetic-set", (&public): "invalid", (&new_field): 22}),
                json!({(&secret): "synthetic-rotate", (&unset_secret): "synthetic-set", (&old_field): 22, (&new_field): 22}),
            ] {
                let mut bad = changed.clone();
                bad["custom_fields"] = fields;
                assert!(
                    request(&app, "PUT", &path, Some(&bad.to_string()), Some(&cookie))
                        .await?
                        .0
                        .is_client_error()
                );
                let mut query =
                    sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT to_jsonb(t) FROM ");
                query.push(table).push(" t WHERE id=").push_bind(id);
                let after: Value = query.build_query_scalar().fetch_one(&pool).await?;
                assert!(before == after, "failed update changed entity");
                let current: (Uuid, Uuid, String) = sqlx::query_as("SELECT b.id,b.secret_id,s.encrypted_value FROM secret_usage_binding b JOIN secrets_store s ON s.secret_id=b.secret_id WHERE b.consumer_id=$1 AND b.field_key=$2").bind(id).bind(&secret).fetch_one(&pool).await?;
                assert!(
                    binding == current,
                    "failed update changed secret binding or ciphertext revision"
                );
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id=$1 AND field_key=$2").bind(id).bind(&unset_secret).fetch_one(&pool).await?;
                assert_eq!(count, 0);
            }
            changed["custom_fields"] = json!({(&new_field): 22});
            assert_eq!(
                request(
                    &app,
                    "PUT",
                    &path,
                    Some(&changed.to_string()),
                    Some(&cookie)
                )
                .await?
                .0,
                StatusCode::OK
            );
            let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
            assert_eq!(status, StatusCode::OK);
            let row: Value = serde_json::from_slice(&body)?;
            assert!(row["custom_fields"].get(&old_field).is_none());
            assert_eq!(row["custom_fields"][&secret], "****");
            let mut query =
                sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT custom_field_data FROM ");
            query.push(table).push(" WHERE id=").push_bind(id);
            let raw: Value = query.build_query_scalar().fetch_one(&pool).await?;
            assert_eq!(raw[&old_field], 11);
            assert!(raw.get(&secret).is_none());
            assert!(raw.get(&unset_secret).is_none());
            assert_eq!(
                request(&app, "PUT", &path, Some(&base.to_string()), Some(&cookie))
                    .await?
                    .0,
                StatusCode::OK
            );
            let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                serde_json::from_slice::<Value>(&body)?["custom_fields"][&old_field],
                11
            );
        }
    }
    Ok(())
}
