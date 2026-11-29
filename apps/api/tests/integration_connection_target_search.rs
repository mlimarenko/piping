mod common;

use axum::{Router, http::StatusCode};
use chrono::{Duration, Utc};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request, request_with_auth};
use piping_backend::contexts::playbooks::infrastructure::persistence::repositories::playbook_repository::PlaybookChildScanAuthority;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::native::collected_facts_repository::{
    CollectedFactsGroupStatus, CollectedFactsIngestRequest, CollectedFactsInventoryKind,
    SqlxCollectedFactsRepository,
};
use piping_monitoring::application::latest_scalar::{
    LatestScalar, ScalarKey, generation, write,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn related_site_number_outranks_ip_component() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (matching, _) = common::seed_device(&pool, &format!("site-number-{suffix}")).await?;
    let (decoy, _) = common::seed_device(&pool, &format!("address-{suffix}")).await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(matching)
        .fetch_one(&pool)
        .await?;
    let field = format!("number_{suffix}");
    let definition: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,search_weight) VALUES ($1,'integer',100) RETURNING id")
        .bind(&field).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='site'")
        .bind(definition).execute(&pool).await?;
    sqlx::query("UPDATE dcim_site SET custom_field_data=$2 WHERE id=$1")
        .bind(site)
        .bind(json!({&field:123}))
        .execute(&pool)
        .await?;
    let address =
        std::net::Ipv6Addr::from((0x123_u128 << 112) | (decoy.as_u128() & ((1_u128 << 112) - 1)))
            .to_string();
    let ip: Uuid = sqlx::query_scalar("INSERT INTO ipam_ipaddress(address,status,custom_field_data,dns_name,description,comments) VALUES ($1::inet,'active','{}','','','') RETURNING id")
        .bind(address).fetch_one(&pool).await?;
    sqlx::query("UPDATE dcim_device SET primary_ip6_id=$2 WHERE id=$1")
        .bind(decoy)
        .bind(ip)
        .execute(&pool)
        .await?;
    let app = piping_backend::app::build_router(state);
    let cookie = principal(
        &pool,
        &app,
        Some(vec![
            format!("inventory:{matching}"),
            format!("inventory:{decoy}"),
            format!("inventory:{site}"),
        ]),
        Some(vec![matching.to_string(), decoy.to_string()]),
    )
    .await?;
    let result = page(&app, &cookie, "123", &[]).await?;
    assert_eq!(ids(&result), [matching.to_string(), decoy.to_string()]);
    assert!(
        result["items"][1]["search_hit"]["matches"]
            .as_array()
            .ok_or("matches")?
            .iter()
            .any(|item| item["field"] == "address")
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn workspace_ordering_keeps_visible_keys_and_exact_pages() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (alpha, _) = common::seed_device(&pool, &format!("a-{suffix}")).await?;
    let (zulu, _) = common::seed_device(&pool, &format!("z-{suffix}")).await?;
    let _ = common::seed_device(&pool, &format!("denied-{suffix}")).await?;
    let app = piping_backend::app::build_router(state);
    let user = principal(
        &pool,
        &app,
        Some(vec![format!("inventory:{alpha}"), format!("inventory:{zulu}")]),
        Some(vec![alpha.to_string(), zulu.to_string()]),
    )
    .await?;
    let stale_order = json!([
        {"field":format!("cf_missing_{suffix}"),"direction":"asc"},
        {"field":"site.name","direction":"desc"},
        {"field":"name","direction":"asc"}
    ])
    .to_string();
    let (status, _) = request(
        &app,
        "GET",
        &path("", &[("ordering", &stale_order)]),
        None,
        Some(&user),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let effective = json!([{"field":"name","direction":"asc","category_value_ids":[]}]);
    for group_order in ["", "region,site"] {
        for (offset, expected) in [("0", alpha), ("1", zulu)] {
            let result = page(
                &app,
                &user,
                "",
                &[
                    ("group_order", group_order),
                    ("ordering", &stale_order),
                    ("limit", "1"),
                    ("offset", offset),
                ],
            )
            .await?;
            assert_eq!(result["ordering"], effective);
            assert_eq!(result["total"], 2);
            assert_eq!(ids(&result), [expected.to_string()]);
            assert!(result["items"][0]["site_id"].is_null());
        }
    }
    let empty = page(&app, &user, "", &[("group_order", ""), ("ordering", "[]")]).await?;
    assert_eq!(empty["ordering"], json!([]));
    let saved = page(&app, &user, "", &[("group_order", "")]).await?;
    assert_eq!(saved["ordering"], effective);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn related_site_integer_outranks_description_and_requires_parent_access() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (matching, matching_name) =
        common::seed_device(&pool, &format!("z-parent-{suffix}")).await?;
    let (decoy, _) = common::seed_device(&pool, &format!("a-description-{suffix}")).await?;
    let (not_applicable, _) =
        common::seed_device(&pool, &format!("not-applicable-{suffix}")).await?;
    let (denied_host, _) = common::seed_device(&pool, &format!("denied-host-{suffix}")).await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(matching)
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET site_id=$2 WHERE id=$1")
        .bind(denied_host)
        .bind(site)
        .execute(&pool)
        .await?;
    let number = 10_000_000_i64 + (matching.as_u128() % 90_000_000) as i64;
    let field = format!("related_{suffix}");
    let definition: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,search_weight) VALUES ($1,'integer',100) RETURNING id")
        .bind(&field).fetch_one(&pool).await?;
    let hidden_field = format!("hidden_{suffix}");
    let private_value = format!("private{suffix}");
    let secret_field = format!("secret_{suffix}");
    let secret_value = format!("secretvalue{suffix}");
    let hidden_definition: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,ui_visible) VALUES ($1,'text','hidden') RETURNING id")
        .bind(&hidden_field).fetch_one(&pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='site'")
        .bind(hidden_definition).execute(&pool).await?;
    let secret_definition: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type,is_secret) VALUES ($1,'text',true) RETURNING id",
    )
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='site'")
        .bind(secret_definition).execute(&pool).await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='site'")
        .bind(definition).execute(&pool).await?;
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("type-{suffix}"))
            .fetch_one(&pool)
            .await?;
    sqlx::query(
        "INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)",
    )
    .bind(definition)
    .bind(site_type)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE dcim_site SET custom_field_data=$2,site_type_id=$3 WHERE id=$1")
        .bind(site)
        .bind(json!({&field:number,&hidden_field:&private_value,&secret_field:&secret_value}))
        .bind(site_type)
        .execute(&pool)
        .await?;
    let other_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(not_applicable)
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET custom_field_data=$2 WHERE id=$1")
        .bind(other_site)
        .bind(json!({&field:number}))
        .execute(&pool)
        .await?;
    let region_name = format!("regionguard{suffix}");
    let region: Uuid = sqlx::query_scalar("INSERT INTO dcim_region(custom_field_data,name,slug,description,comments,lft,rght,tree_id,level) VALUES ('{}',$1,$1,'','',0,0,0,0) RETURNING id")
        .bind(&region_name).fetch_one(&pool).await?;
    sqlx::query("UPDATE dcim_site SET region_id=$2 WHERE id=$1")
        .bind(site)
        .bind(region)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET description=$2 WHERE id=$1")
        .bind(decoy)
        .bind(number.to_string())
        .execute(&pool)
        .await?;
    let vm: Uuid = sqlx::query_scalar("INSERT INTO virtualization_virtualmachine(custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id) VALUES ('{}',$1,'active','','',0,0,'','inherit',$2) RETURNING id")
        .bind(format!("zz-parent-{suffix}"))
        .bind(site)
        .fetch_one(&pool)
        .await?;
    let app = piping_backend::app::build_router(state);
    let visible = principal(
        &pool,
        &app,
        Some(vec![
            format!("inventory:{matching}"),
            format!("inventory:{decoy}"),
            format!("inventory:{vm}"),
            format!("inventory:{site}"),
            format!("inventory:{not_applicable}"),
            format!("inventory:{other_site}"),
            format!("inventory:{denied_host}"),
        ]),
        Some(vec![
            matching.to_string(),
            decoy.to_string(),
            vm.to_string(),
            not_applicable.to_string(),
        ]),
    )
    .await?;
    let hidden = principal(
        &pool,
        &app,
        Some(vec![
            format!("inventory:{matching}"),
            format!("inventory:{decoy}"),
            format!("inventory:{vm}"),
        ]),
        Some(vec![
            matching.to_string(),
            decoy.to_string(),
            vm.to_string(),
        ]),
    )
    .await?;
    let region_only = principal(
        &pool,
        &app,
        Some(vec![
            format!("inventory:{matching}"),
            format!("inventory:{region}"),
        ]),
        Some(vec![matching.to_string()]),
    )
    .await?;
    assert_eq!(
        page(&app, &region_only, &region_name, &[]).await?["total"],
        0
    );
    let first = page(&app, &visible, &number.to_string(), &[("limit", "1")]).await?;
    assert_eq!(page(&app, &visible, &private_value, &[]).await?["total"], 0);
    assert_eq!(page(&app, &visible, &secret_value, &[]).await?["total"], 0);
    assert_eq!(ids(&first), [matching.to_string()]);
    assert_eq!(first["total"], 3);
    let hit = &first["items"][0]["search_hit"];
    assert!(
        hit["matches"]
            .as_array()
            .ok_or("matches")?
            .iter()
            .any(|item| item["field"] == format!("site.cf_{field}")
                && item["related_object"]["object_id"] == site.to_string())
    );
    let second = page(
        &app,
        &visible,
        &number.to_string(),
        &[("limit", "1"), ("offset", "1")],
    )
    .await?;
    assert_eq!(ids(&second), [vm.to_string()]);
    assert_eq!(second["total"], 3);
    let third = page(
        &app,
        &visible,
        &number.to_string(),
        &[("limit", "1"), ("offset", "2")],
    )
    .await?;
    assert_eq!(ids(&third), [decoy.to_string()]);
    let result = page(&app, &hidden, &number.to_string(), &[]).await?;
    assert_eq!(ids(&result), [decoy.to_string()]);
    assert!(result.to_string().find(&site.to_string()).is_none());
    assert!(result["items"][0]["site_id"].is_null());
    assert!(result["items"][0]["site_name"].is_null());
    assert_eq!(result["items"][0]["search_hit"]["path"], json!([]));
    let hidden_filter = page(&app, &hidden, "", &[("site_id", &site.to_string())]).await?;
    assert_eq!(hidden_filter["total"], 0);
    let admin = common::login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin")?;
    let token_request = json!({"name":format!("parent-scope-{suffix}"),"scopes":[
        {"action":"read","resource_type":"connection_target"},
        {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{matching}")},
        {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{decoy}")},
        {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{vm}")}
    ]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&token_request.to_string()),
        Some(&admin),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token: Value = serde_json::from_slice(&body)?;
    let token = token["token_value"].as_str().ok_or("token")?;
    let (status, body) = request_with_auth(
        &app,
        "GET",
        &path(&number.to_string(), &[]),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let pat_result: Value = serde_json::from_slice(&body)?;
    assert_eq!(ids(&pat_result), [decoy.to_string()]);
    assert!(pat_result["items"][0]["site_id"].is_null());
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
            .any(|item| item["field"] == format!("site.cf_{field}"))
    );
    let denied_order = json!([{"field":format!("site.cf_{field}"),"direction":"asc"}]).to_string();
    let (status, _) = request_with_auth(
        &app,
        "GET",
        &path("", &[("ordering", &denied_order)]),
        None,
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let site_only_request = json!({"name":format!("site-only-{suffix}"),"scopes":[
        {"action":"read","resource_type":"connection_target"},
        {"action":"read","resource_type":"inventory","resource_pattern":format!("inventory:{site}")}
    ]});
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&site_only_request.to_string()),
        Some(&admin),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let site_only: Value = serde_json::from_slice(&body)?;
    let site_only = site_only["token_value"].as_str().ok_or("site-only token")?;
    let (status, body) = request_with_auth(
        &app,
        "GET",
        &path(&format!("{number} {suffix}"), &[]),
        None,
        None,
        Some(site_only),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&body)?["total"], 0);
    let (status, body) = request_with_auth(
        &app,
        "GET",
        &path(&matching_name, &[]),
        None,
        None,
        Some(site_only),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let site_only_result: Value = serde_json::from_slice(&body)?;
    assert_eq!(ids(&site_only_result), [matching.to_string()]);
    assert!(site_only_result["items"][0]["site_id"].is_null());
    assert_eq!(
        site_only_result["items"][0]["search_hit"]["path"],
        json!([])
    );
    let (status, body) = request_with_auth(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        None,
        Some(site_only),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let site_only_metadata: Value = serde_json::from_slice(&body)?;
    assert!(
        !site_only_metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == format!("site.cf_{field}"))
    );

    let (missing, _) = common::seed_device(&pool, &format!("missing-{suffix}")).await?;
    let (invalid, _) = common::seed_device(&pool, &format!("invalid-{suffix}")).await?;
    let decoy_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(decoy)
        .fetch_one(&pool)
        .await?;
    let missing_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(missing)
        .fetch_one(&pool)
        .await?;
    let invalid_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(invalid)
        .fetch_one(&pool)
        .await?;
    for (id, value) in [(site, json!(2)), (decoy_site, json!(10))] {
        sqlx::query("UPDATE dcim_site SET site_type_id=$2,custom_field_data=$3 WHERE id=$1")
            .bind(id)
            .bind(site_type)
            .bind(json!({&field:value}))
            .execute(&pool)
            .await?;
    }
    sqlx::query("UPDATE dcim_site SET site_type_id=$2 WHERE id=$1")
        .bind(missing_site)
        .bind(site_type)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET site_type_id=$2,custom_field_data=$3 WHERE id=$1")
        .bind(invalid_site)
        .bind(site_type)
        .bind(json!({&field:"invalid integer"}))
        .execute(&pool)
        .await?;
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/inventory/list-fields?context=connections",
        None,
        Some(&admin),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let metadata: Value = serde_json::from_slice(&body)?;
    assert!(
        metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .any(|item| item["field"] == format!("site.cf_{field}")
                && item["sortable"] == true
                && item["origin"]["relation"] == "site"
                && item["origin"]["object_type"] == "dcim.site")
    );
    let ordering = json!([{"field":format!("site.cf_{field}"),"direction":"asc"}, {"field":"site.name","direction":"asc"}]).to_string();
    let projection_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("context", "connections")
        .append_pair("projection", "ordering")
        .append_pair("ordering", &ordering)
        .finish();
    let projection_path = format!("/api/v1/inventory/list-fields?{projection_query}");
    let (status, body) = request(&app, "GET", &projection_path, None, Some(&admin)).await?;
    assert_eq!(status, StatusCode::OK);
    let projection: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        projection["ordering"].as_array().ok_or("ordering")?.len(),
        2
    );
    for requested in [format!("site.cf_{field}"), "site.name".to_string()] {
        assert!(
            projection["fields"]
                .as_array()
                .ok_or("fields")?
                .iter()
                .any(|item| item["field"] == requested && item["origin"]["relation"] == "site")
        );
    }
    let (status, body) =
        request_with_auth(&app, "GET", &projection_path, None, None, Some(site_only)).await?;
    assert_eq!(status, StatusCode::OK);
    let denied: Value = serde_json::from_slice(&body)?;
    assert_eq!(denied["ordering"], json!([]));
    assert_eq!(denied["fields"], json!([]));
    let sites = format!("{site},{decoy_site},{missing_site},{invalid_site}");
    let result = page(
        &app,
        &admin,
        "",
        &[("site_id", &sites), ("ordering", &ordering)],
    )
    .await?;
    let ascending = ids(&result);
    assert_eq!(ascending.len(), 6);
    let mut site_hosts = ascending[..3].to_vec();
    site_hosts.sort();
    let mut expected_site_hosts = [
        matching.to_string(),
        denied_host.to_string(),
        vm.to_string(),
    ];
    expected_site_hosts.sort();
    assert_eq!(site_hosts, expected_site_hosts);
    assert_eq!(
        ascending[3..],
        [decoy.to_string(), invalid.to_string(), missing.to_string()]
    );
    let descending = json!([{"field":format!("site.cf_{field}"),"direction":"desc"}, {"field":"site.name","direction":"asc"}]).to_string();
    let result = page(
        &app,
        &admin,
        "",
        &[("site_id", &sites), ("ordering", &descending)],
    )
    .await?;
    let descending_ids = ids(&result);
    assert_eq!(descending_ids.len(), 6);
    assert_eq!(descending_ids[0], decoy.to_string());
    let mut site_hosts = descending_ids[1..4].to_vec();
    site_hosts.sort();
    assert_eq!(site_hosts, expected_site_hosts);
    assert_eq!(
        descending_ids[4..],
        [invalid.to_string(), missing.to_string()]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn workspace_search_covers_collected_host_fields_and_visible_relations() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (device, _) = common::seed_device(&pool, &format!("collected{suffix}")).await?;
    let (site, role, device_type, manufacturer): (Uuid, Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT d.site_id,d.role_id,d.device_type_id,t.manufacturer_id FROM dcim_device d JOIN dcim_devicetype t ON t.id=d.device_type_id WHERE d.id=$1",
    ).bind(device).fetch_one(&pool).await?;
    let mut related = Vec::new();
    for (key, table, column, id) in [
        ("site", "dcim_site", "name", site),
        ("role", "dcim_devicerole", "name", role),
        ("device_type", "dcim_devicetype", "model", device_type),
        ("manufacturer", "dcim_manufacturer", "name", manufacturer),
    ] {
        let label = format!("{}{}", key.replace('_', ""), suffix);
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET {column}=$2 WHERE id=$1"
        )))
        .bind(id)
        .bind(&label)
        .execute(&pool)
        .await?;
        related.push((key, id, label));
    }
    let tenant_label = format!("tenant{suffix}");
    let tenant: Uuid = sqlx::query_scalar("INSERT INTO tenancy_tenant(custom_field_data,name,slug,description,comments) VALUES ('{}',$1,$1,'','') RETURNING id")
        .bind(&tenant_label).fetch_one(&pool).await?;
    let region_label = format!("region{suffix}");
    let region: Uuid = sqlx::query_scalar("INSERT INTO dcim_region(custom_field_data,name,slug,description,comments,lft,rght,tree_id,level) VALUES ('{}',$1,$1,'','',0,0,0,0) RETURNING id")
        .bind(&region_label).fetch_one(&pool).await?;
    sqlx::query("UPDATE dcim_site SET region_id=$2 WHERE id=$1")
        .bind(site)
        .bind(region)
        .execute(&pool)
        .await?;
    let cluster_label = format!("cluster{suffix}");
    let cluster_type: Uuid = sqlx::query_scalar("INSERT INTO virtualization_clustertype(custom_field_data,name,slug,description,comments) VALUES ('{}',$1,$1,'','') RETURNING id")
        .bind(&cluster_label).fetch_one(&pool).await?;
    let cluster: Uuid = sqlx::query_scalar("INSERT INTO virtualization_cluster(custom_field_data,name,type_id,status,description,comments,tenant_id) VALUES ('{}',$1,$2,'active','','',$3) RETURNING id")
        .bind(&cluster_label).bind(cluster_type).bind(tenant).fetch_one(&pool).await?;
    let vm: Uuid = sqlx::query_scalar("INSERT INTO virtualization_virtualmachine(custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id,tenant_id,cluster_id) VALUES ('{}',$1,'active','','',0,0,'','inherit',$2,$3,$4,$5) RETURNING id")
        .bind(format!("vm{suffix}")).bind(site).bind(role).bind(tenant).bind(cluster).fetch_one(&pool).await?;
    sqlx::query("UPDATE dcim_device SET tenant_id=$2,cluster_id=$3 WHERE id=$1")
        .bind(device)
        .bind(tenant)
        .bind(cluster)
        .execute(&pool)
        .await?;
    related.extend([
        ("tenant", tenant, tenant_label),
        ("region", region, region_label),
        ("cluster", cluster, cluster_label),
    ]);

    let serial = format!("collectedserial{suffix}");
    let product_uuid = Uuid::now_v7().to_string();
    let raw_marker = format!("rawprivate{suffix}");
    let platform_label = format!("platform{suffix}");
    let repository = SqlxCollectedFactsRepository::new(
        pool.clone(),
        std::sync::Arc::new(PlaybookChildScanAuthority),
    );
    let mut platform_id = None;
    let mut collected_addresses = Vec::new();
    for (kind, host) in [
        (CollectedFactsInventoryKind::Device, device),
        (CollectedFactsInventoryKind::VirtualMachine, vm),
    ] {
        let address = std::net::Ipv6Addr::from(
            (0x2001_0db8_u128 << 96) | (host.as_u128() & ((1_u128 << 96) - 1)),
        );
        let cidr = format!("{address}/128");
        let request: CollectedFactsIngestRequest = serde_json::from_value(json!({
            "run_group_id": Uuid::now_v7(), "run_id": Uuid::now_v7(),
            "connection_target_id": host, "inventory_kind": kind, "inventory_id": host,
            "platform": {"name": platform_label, "slug": platform_label},
            "hardware": {
                "serial": (host == device).then(|| serial.clone()),
                "product_uuid": (host == vm).then(|| product_uuid.clone()),
                "cpu_count": 37, "memory_mb": 78673, "disk_mb": 102400
            },
            "interfaces": [{"name": "eth0", "addresses": [cidr]}],
            "write_policy": {"write_device_type": false},
            "observed_at": Utc::now(), "raw_facts": {"private_scalar": raw_marker}
        }))?;
        let result = repository.ingest(request).await?;
        assert!(result.ingested);
        let groups: &[&str] = if host == vm {
            &[
                "serial",
                "platform",
                "resources",
                "interfaces",
                "ip_addresses",
            ]
        } else {
            &["serial", "platform", "interfaces", "ip_addresses"]
        };
        for name in groups {
            assert!(
                result.groups.iter().any(|outcome| outcome.group == *name
                    && outcome.write.status == CollectedFactsGroupStatus::Success),
                "{name}: {:?}",
                result.groups
            );
        }
        let resolved = result.platform_id.ok_or("collected platform id")?;
        if let Some(previous) = platform_id {
            assert_eq!(previous, resolved);
        }
        platform_id = Some(resolved);
        let ip: (Uuid, String) =
            sqlx::query_as("SELECT id,address::text FROM ipam_ipaddress WHERE address=$1::inet")
                .bind(&cidr)
                .fetch_one(&pool)
                .await?;
        collected_addresses.push(ip);
    }
    related.push(("platform", platform_id.ok_or("platform")?, platform_label));
    let app = piping_backend::app::build_router(state);
    let admin = common::login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin")?;
    let mut grants = vec![format!("inventory:{device}"), format!("inventory:{vm}")];
    grants.extend(related.iter().map(|(_, id, _)| format!("inventory:{id}")));
    let targets = vec![device.to_string(), vm.to_string()];
    let with_relations = principal(&pool, &app, Some(grants), Some(targets.clone())).await?;
    let hosts_only = principal(
        &pool,
        &app,
        Some(vec![
            format!("inventory:{device}"),
            format!("inventory:{vm}"),
        ]),
        Some(targets),
    )
    .await?;
    for (term, field, host, match_kind) in [
        (serial.as_str(), "serial", device, "whole_field"),
        (product_uuid.as_str(), "serial", vm, "whole_field"),
        ("78673", "memory", vm, "whole_field"),
        ("37", "vcpus", vm, "whole_field"),
        ("37.00", "vcpus", vm, "whole_field"),
        ("37 78673", "vcpus", vm, "exact_token"),
        ("37.00 78673", "vcpus", vm, "exact_token"),
        ("+00037.0000 00078673", "vcpus", vm, "exact_token"),
        ("100 78673", "disk", vm, "exact_token"),
    ] {
        let result = page(&app, &hosts_only, term, &[]).await?;
        assert_eq!(
            ids(&result).first(),
            Some(&host.to_string()),
            "{term}: {result}"
        );
        let generic = inventory_page(
            &app,
            &hosts_only,
            term,
            "dcim.device,virtualization.virtualmachine",
        )
        .await?;
        assert_eq!(
            inventory_ids(&generic).first(),
            Some(&host.to_string()),
            "{term}: {generic}"
        );
        for matches in [
            &result["items"][0]["search_hit"]["matches"],
            &inventory_category(&generic)["items"][0]["matches"],
        ] {
            let scalar = matches
                .as_array()
                .ok_or("matches")?
                .iter()
                .find(|item| item["field"] == field)
                .ok_or("collected field snippet")?;
            assert_eq!(scalar["match_kind"], match_kind, "{term}: {scalar}");
            let expected_number = match field {
                "vcpus" => Some(37.0),
                "memory" => Some(78673.0),
                "disk" => Some(100.0),
                _ => None,
            };
            if let Some(expected) = expected_number {
                assert_eq!(scalar["value"].as_f64(), Some(expected), "{term}: {scalar}");
            }
        }
    }
    for (term, field) in [("3 78673", "vcpus"), ("37.5", "vcpus"), ("7867", "memory")] {
        let result = page(&app, &hosts_only, term, &[]).await?;
        assert!(
            result["items"]
                .as_array()
                .ok_or("items")?
                .iter()
                .all(|item| {
                    item["search_hit"]["matches"]
                        .as_array()
                        .is_some_and(|matches| matches.iter().all(|entry| entry["field"] != field))
                }),
            "numeric values must not match prefixes or substrings: {term}: {result}"
        );
    }
    for (field, _, label) in &related {
        let result = page(&app, &with_relations, label, &[]).await?;
        let expected = if matches!(*field, "device_type" | "manufacturer") {
            vec![device]
        } else {
            vec![device, vm]
        };
        let mut expected_ids: Vec<String> = expected.into_iter().map(|id| id.to_string()).collect();
        let mut actual_ids = ids(&result);
        expected_ids.sort();
        actual_ids.sort();
        assert_eq!(actual_ids, expected_ids, "related {field}");
        let generic = inventory_page(
            &app,
            &with_relations,
            label,
            "dcim.device,virtualization.virtualmachine",
        )
        .await?;
        let mut generic_ids: Vec<String> = inventory_category(&generic)["items"]
            .as_array()
            .ok_or("inventory items")?
            .iter()
            .map(|hit| {
                hit["identity"]["object"]["object_id"]
                    .as_str()
                    .expect("object id")
                    .to_owned()
            })
            .collect();
        generic_ids.sort();
        assert_eq!(
            generic_ids, expected_ids,
            "both consumers cover related {field}"
        );
        for item in result["items"].as_array().ok_or("items")? {
            assert!(
                item["search_hit"]["matches"]
                    .as_array()
                    .ok_or("matches")?
                    .iter()
                    .any(|item| item["field"]
                        == if *field == "site" { "site.name" } else { field }
                        && item["match_kind"] == "whole_field")
            );
        }
        assert_eq!(
            page(&app, &hosts_only, label, &[]).await?["total"],
            0,
            "related {field} requires its own visibility"
        );
        let generic_body = inventory_page(
            &app,
            &hosts_only,
            label,
            "dcim.device,virtualization.virtualmachine",
        )
        .await?;
        assert_eq!(
            inventory_category(&generic_body)["total"],
            0,
            "generic search also requires visibility of related {field}"
        );
    }
    let addresses_only = principal(
        &pool,
        &app,
        Some(
            collected_addresses
                .iter()
                .map(|(id, _)| format!("inventory:{id}"))
                .collect(),
        ),
        None,
    )
    .await?;
    for (id, address) in collected_addresses {
        let body = inventory_page(&app, &addresses_only, &address, "ipam.ipaddress").await?;
        let group = inventory_category(&body);
        assert_eq!(group["total"], 1);
        assert_eq!(
            group["items"][0]["identity"]["object"]["object_id"],
            id.to_string()
        );
        assert!(
            group["items"][0]["matches"]
                .as_array()
                .ok_or("IP matches")?
                .iter()
                .any(|item| item["field"] == "address" && item["match_kind"] == "whole_field")
        );
        let hidden = inventory_page(&app, &hosts_only, &address, "ipam.ipaddress").await?;
        assert_eq!(
            inventory_category(&hidden)["total"],
            0,
            "visibility of the host does not grant visibility of its collected IP object"
        );
    }
    assert_eq!(
        page(&app, &admin, &raw_marker, &[]).await?["total"],
        0,
        "raw collected JSON is not a search source"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn workspace_numeric_terms_are_atomic_on_both_search_surfaces() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    // Keep incidental text from satisfying a partial numeric query.
    let letters: String = suffix
        .chars()
        .map(|digit| {
            char::from_u32(u32::from('a') + digit.to_digit(16).expect("hex suffix"))
                .expect("letter")
        })
        .collect();
    let (device, _) = common::seed_device(&pool, &format!("numeric-{suffix}")).await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(&pool)
        .await?;
    let signed_field = format!("signed_{suffix}");
    let definition: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_field(name,field_type) VALUES ($1,'decimal') RETURNING id",
    )
    .bind(&signed_field)
    .fetch_one(&pool)
    .await?;
    sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='virtualization' AND model='virtualmachine'")
        .bind(definition).execute(&pool).await?;
    let integral = Uuid::now_v7();
    let fractional = Uuid::now_v7();
    let split = Uuid::now_v7();
    let ip_decoy = Uuid::now_v7();
    let serial = format!("asset-37.5-rack-{letters}");
    for (id, name, cpu, memory, disk, custom) in [
        (
            integral,
            format!("alpha-integral-{letters}"),
            "37.00",
            78673,
            100,
            json!({}),
        ),
        (
            fractional,
            format!("alpha-node-37.example-{letters}"),
            "37.50",
            78673,
            100,
            json!({&signed_field:-37.5}),
        ),
        (
            split,
            format!("alpha-split-{letters}"),
            "37.00",
            5,
            100,
            json!({}),
        ),
        (
            ip_decoy,
            format!("alpha-ip-decoy-{letters}"),
            "203.00",
            0,
            113,
            json!({&signed_field:7}),
        ),
    ] {
        sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,vcpus,memory,disk) VALUES ($1,$2,$3,'active','','',0,0,$4,'inherit',$5,$6::numeric,$7,$8)")
            .bind(id).bind(custom).bind(name).bind(if id == fractional { serial.as_str() } else { "" })
            .bind(site).bind(cpu).bind(memory).bind(disk).execute(&pool).await?;
    }
    let app = piping_backend::app::build_router(state);
    let hosts = [integral, fractional, split, ip_decoy];
    let cookie = principal(
        &pool,
        &app,
        Some(hosts.iter().map(|id| format!("inventory:{id}")).collect()),
        Some(hosts.iter().map(ToString::to_string).collect()),
    )
    .await?;
    let signed_search_field = format!("cf_{signed_field}");
    for (term, expected, numeric_field) in [
        ("37.00 78673", Some(integral), Some("vcpus")),
        ("+00037.0000 00078673", Some(integral), Some("vcpus")),
        ("37.5 alpha", Some(fractional), Some("vcpus")),
        ("00037.5000 alpha", Some(fractional), Some("vcpus")),
        ("3.75e1 alpha", Some(fractional), Some("vcpus")),
        (
            "-037.5000 alpha",
            Some(fractional),
            Some(signed_search_field.as_str()),
        ),
        (
            "-3.75e+1 alpha",
            Some(fractional),
            Some(signed_search_field.as_str()),
        ),
        ("3.7 alpha", None, None),
        ("37.5001 alpha", None, None),
        ("7867 alpha", None, None),
        ("203.0.113.7", None, None),
        ("node-37.example", Some(fractional), None),
        (serial.as_str(), Some(fractional), None),
    ] {
        let expected: Vec<String> = expected.into_iter().map(|id| id.to_string()).collect();
        let targets = page(&app, &cookie, term, &[]).await?;
        assert_eq!(ids(&targets), expected, "Connections {term}: {targets}");
        let inventory =
            inventory_page(&app, &cookie, term, "virtualization.virtualmachine").await?;
        assert_eq!(
            inventory_ids(&inventory),
            expected,
            "Inventory {term}: {inventory}"
        );
        if let Some(field) = numeric_field {
            let inventory_group = inventory_category(&inventory);
            for matches in [
                &targets["items"][0]["search_hit"]["matches"],
                &inventory_group["items"][0]["matches"],
            ] {
                assert!(
                    matches.as_array().ok_or("matches")?.iter().any(|entry| {
                        entry["field"] == field && entry["match_kind"] == "exact_token"
                    }),
                    "{term}: {matches}"
                );
            }
        }
    }
    Ok(())
}

async fn inventory_page(app: &Router, cookie: &str, term: &str, types: &str) -> TestResult<Value> {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("q", term)
        .append_pair("types", types)
        .finish();
    let (status, body) = request(
        app,
        "GET",
        &format!("/api/v1/search?{query}"),
        None,
        Some(cookie),
    )
    .await?;
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(status, StatusCode::OK, "{body}");
    Ok(body)
}

fn path(term: &str, params: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.append_pair("search", term);
    for (key, value) in params {
        query.append_pair(key, value);
    }
    format!("/api/v1/connections/targets?{}", query.finish())
}

async fn page(
    app: &Router,
    cookie: &str,
    term: &str,
    params: &[(&str, &str)],
) -> TestResult<Value> {
    let (status, body) = request(app, "GET", &path(term, params), None, Some(cookie)).await?;
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(status, StatusCode::OK, "{}: {body}", path(term, params));
    Ok(body)
}

fn ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("target id").to_owned())
        .collect()
}

fn inventory_category(body: &Value) -> &Value {
    body["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .find(|category| category["category"] == "inventory")
        .expect("inventory category")
}

fn inventory_ids(body: &Value) -> Vec<String> {
    inventory_category(body)["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| {
            item["identity"]["object"]["object_id"]
                .as_str()
                .expect("object id")
                .to_owned()
        })
        .collect()
}

async fn principal(
    pool: &sqlx::PgPool,
    app: &Router,
    inventory: Option<Vec<String>>,
    targets: Option<Vec<String>>,
) -> TestResult<String> {
    let id = Uuid::now_v7();
    let name = format!("workspace-search-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&name).bind(format!("{name}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    for (resource, grants) in [("INVENTORY", inventory), ("CONNECTION_TARGET", targets)] {
        if let Some(grants) = grants {
            sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]',$2,$3,$4)")
                .bind(format!("{name}-{resource}")).bind(json!([resource])).bind(json!([format!("user:{id}")])).bind(json!(grants)).execute(pool).await?;
        }
    }
    common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login".into())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn workspace_consumer_uses_ranked_visible_scalars_before_pagination() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let serial = format!("serial{suffix}");
    let custom = format!("custom{suffix}");
    let latest = format!("latest{suffix}");
    let related = format!("place{suffix}");
    let forbidden = format!("forbidden{suffix}");
    let (exact, exact_name) = common::seed_device(&pool, &format!("z-workspace-{suffix}")).await?;
    let (prefix, _) = common::seed_device(&pool, &format!("b-workspace-{suffix}")).await?;
    let (substring, _) = common::seed_device(&pool, &format!("a-workspace-{suffix}")).await?;
    let mut address_bytes = *exact.as_bytes();
    address_bytes[..4].copy_from_slice(&[0x20, 0x01, 0x0d, 0xb8]);
    let address = std::net::Ipv6Addr::from(address_bytes).to_string();
    let ip: Uuid = sqlx::query_scalar(
        "INSERT INTO ipam_ipaddress(address,status,custom_field_data,dns_name,description,comments) VALUES ($1::inet,'active','{}','','','') RETURNING id",
    )
    .bind(&address)
    .fetch_one(&pool)
    .await?;
    sqlx::query("UPDATE dcim_device SET primary_ip6_id=$2 WHERE id=$1")
        .bind(exact)
        .bind(ip)
        .execute(&pool)
        .await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(exact)
        .fetch_one(&pool)
        .await?;
    let field = format!("workspace_{suffix}");
    for (name, secret, hidden) in [
        (&field, false, "always"),
        (&format!("secret_{suffix}"), true, "always"),
        (&format!("hidden_{suffix}"), false, "hidden"),
    ] {
        let definition: Uuid = sqlx::query_scalar("INSERT INTO custom_field(name,field_type,is_secret,ui_visible) VALUES ($1,'text',$2,$3) RETURNING id")
            .bind(name).bind(secret).bind(hidden).fetch_one(&pool).await?;
        sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE app_label='dcim' AND model='device'")
            .bind(definition).execute(&pool).await?;
    }
    sqlx::query("UPDATE dcim_site SET name=$2 WHERE id=$1")
        .bind(site)
        .bind(&related)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET serial=$2,custom_field_data=$3,local_context_data=$4 WHERE id=$1")
        .bind(exact).bind(&serial).bind(json!({&field:custom,format!("secret_{suffix}"):forbidden,format!("hidden_{suffix}"):forbidden}))
        .bind(json!({"ansible":{"raw_facts":{"unsafe":forbidden}}})).execute(&pool).await?;
    for (id, name, description, asset) in [
        (
            prefix,
            format!("{serial}extension"),
            format!("{custom}extension"),
            format!("{latest}extension"),
        ),
        (
            substring,
            format!("x{serial}x"),
            format!("x{custom}x"),
            format!("x{latest}x"),
        ),
    ] {
        sqlx::query("UPDATE dcim_device SET name=$2,description=$3,asset_tag=$4,site_id=$5,status='offline' WHERE id=$1")
            .bind(id).bind(name).bind(description).bind(asset).bind(site).execute(&pool).await?;
    }
    let source: Uuid = sqlx::query_scalar("INSERT INTO monitoring_query_source(name,slug,query_url) VALUES ($1,$1,'http://127.0.0.1:9/api/v1/query') RETURNING id")
        .bind(format!("workspace-{suffix}")).fetch_one(&pool).await?;
    let metric: Uuid = sqlx::query_scalar("INSERT INTO monitoring_metric_query(name,slug,query,default_show_in_list) VALUES ($1,$1,'up',true) RETURNING id")
        .bind(format!("workspace-{suffix}")).fetch_one(&pool).await?;
    let key = ScalarKey {
        device_id: Some(exact),
        virtual_machine_id: None,
        metric_query_id: metric,
    };
    let now = Utc::now();
    assert!(
        write(
            &pool,
            generation(&pool).await?,
            now,
            std::slice::from_ref(&key),
            &[LatestScalar {
                key: key.clone(),
                query_source_id: source,
                value_type: "text",
                text_value: Some(latest.clone()),
                number_value: None,
                boolean_value: None,
                label: Some("Latest status".into()),
                observed_at: now,
                expires_at: now + Duration::minutes(10),
            }]
        )
        .await?
    );
    let app = piping_backend::app::build_router(state);
    let admin = common::login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin")?;
    for (term, field_name) in [
        (&serial, "serial".to_owned()),
        (&custom, format!("cf_{field}")),
        (&latest, format!("metric_{metric}")),
    ] {
        let result = page(&app, &admin, term, &[]).await?;
        assert_eq!(
            ids(&result),
            [exact, prefix, substring].map(|id| id.to_string())
        );
        let hit = &result["items"][0]["search_hit"];
        assert_eq!(hit["object"]["object_id"], exact.to_string());
        assert_eq!(hit["connection_target_id"], exact.to_string());
        assert_eq!(hit["path"][0]["object_id"], site.to_string());
        assert!(
            hit["matches"]
                .as_array()
                .ok_or("matches")?
                .iter()
                .any(|m| m["field"] == field_name && m["match_kind"] == "whole_field")
        );
        let encoded: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("q", term)
            .append_pair("types", "dcim.device")
            .finish();
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/search?{encoded}"),
            None,
            Some(&admin),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let generic: Value = serde_json::from_slice(&body)?;
        let generic_hit = &inventory_category(&generic)["items"][0];
        assert_eq!(generic_hit["identity"]["kind"], "inventory");
        assert_eq!(generic_hit["identity"]["object"], hit["object"]);
        assert_eq!(generic_hit["identity"]["path"], hit["path"]);
        assert_eq!(
            generic_hit["identity"]["connection_target_id"],
            hit["connection_target_id"]
        );
        assert_eq!(generic_hit["destination"]["kind"], "inventory_resource");
        assert_eq!(
            generic_hit["destination"]["entity"],
            hit["object"]["object_type"]
        );
        assert_eq!(
            generic_hit["matches"], hit["matches"],
            "both consumers share safe contribution and snippet rules"
        );
    }
    let first = page(&app, &admin, &serial, &[("limit", "1")]).await?;
    let second = page(&app, &admin, &serial, &[("limit", "1"), ("offset", "1")]).await?;
    assert_eq!(ids(&first), [exact.to_string()]);
    assert_eq!(ids(&second), [prefix.to_string()]);
    assert_eq!(second["total"], 3);
    let beyond = page(&app, &admin, &serial, &[("offset", "99")]).await?;
    assert_eq!(beyond["total"], 3);
    assert!(ids(&beyond).is_empty());
    let narrowed = page(
        &app,
        &admin,
        &serial,
        &[("status", "active"), ("limit", "1")],
    )
    .await?;
    assert_eq!(narrowed["total"], 1);
    assert_eq!(ids(&narrowed), [exact.to_string()]);
    assert_eq!(page(&app, &admin, &related, &[]).await?["total"], 3);
    assert_eq!(page(&app, &admin, &forbidden, &[]).await?["total"], 0);

    let ct_only = principal(&pool, &app, None, Some(vec![])).await?;
    assert_eq!(
        ids(&page(&app, &ct_only, &address, &[]).await?),
        [exact.to_string()]
    );
    assert_eq!(
        ids(&page(&app, &ct_only, &serial, &[]).await?),
        [prefix, substring].map(|id| id.to_string())
    );
    assert_eq!(
        ids(&page(&app, &ct_only, &exact_name, &[]).await?),
        [exact.to_string()]
    );
    for term in [&custom, &latest, &related, &forbidden] {
        assert_eq!(
            page(&app, &ct_only, term, &[]).await?["total"],
            0,
            "CT alone must not contribute protected fields"
        );
    }
    let single = principal(
        &pool,
        &app,
        Some(vec![format!("inventory:{exact}")]),
        Some(vec![exact.to_string()]),
    )
    .await?;
    for term in [&serial, &custom, &latest] {
        let body = page(&app, &single, term, &[]).await?;
        assert_eq!(ids(&body), [exact.to_string()], "single-host search {term}");
        assert_eq!(body["items"][0]["search_hit"]["path"], json!([]));
    }
    let fields_path = "/api/v1/inventory/list-fields?context=connections";
    let metric_field = format!("metric_{metric}");
    for (cookie, expected_label) in [(&single, Some("Latest status")), (&ct_only, None)] {
        let (status, body) = request(&app, "GET", fields_path, None, Some(cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        let metadata: Value = serde_json::from_slice(&body)?;
        let descriptor = metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .find(|field| field["field"] == metric_field);
        assert_eq!(descriptor.is_some(), expected_label.is_some());
        if let Some(field) = descriptor {
            assert_eq!(field["label"].as_str(), expected_label);
        }
    }
    sqlx::query("UPDATE monitoring_latest_scalar SET observed_at = now() - interval '2 minutes', expires_at = now() - interval '1 minute' WHERE device_id=$1 AND metric_query_id=$2")
        .bind(exact)
        .bind(metric)
        .execute(&pool)
        .await?;
    let (status, body) = request(&app, "GET", fields_path, None, Some(&single)).await?;
    assert_eq!(status, StatusCode::OK);
    let metadata: Value = serde_json::from_slice(&body)?;
    assert!(
        metadata["fields"]
            .as_array()
            .ok_or("fields")?
            .iter()
            .all(|field| field["field"] != metric_field),
        "expired samples must not advertise the metric field"
    );
    assert_eq!(page(&app, &single, &related, &[]).await?["total"], 0);
    let without_ct = principal(&pool, &app, Some(vec![]), None).await?;
    assert_eq!(
        request(&app, "GET", &path(&serial, &[]), None, Some(&without_ct))
            .await?
            .0,
        StatusCode::FORBIDDEN
    );

    let payload = json!({"name":format!("workspace-{suffix}"),"scopes":[{"action":"read","resource_type":"connection_target"}]});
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
    let bearer = token["token_value"].as_str().ok_or("token")?;
    let (status, body) =
        request_with_auth(&app, "GET", &path(&custom, &[]), None, None, Some(bearer)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&body)?["total"], 0);
    let token_id = token["id"].as_str().ok_or("token id")?;
    assert_eq!(
        request(
            &app,
            "POST",
            &format!("/api/v1/user/settings/api-tokens/{token_id}/revoke"),
            None,
            Some(&admin)
        )
        .await?
        .0,
        StatusCode::OK
    );

    for index in 0..105 {
        let (host, _) = common::seed_device(&pool, &format!("batch{suffix}-{index}")).await?;
        sqlx::query("UPDATE dcim_device SET serial=$2 WHERE id=$1")
            .bind(host)
            .bind(&serial)
            .execute(&pool)
            .await?;
    }
    let uncapped = page(&app, &admin, &serial, &[("limit", "150")]).await?;
    assert_eq!(uncapped["limit"], 150);
    assert_eq!(uncapped["total"], 108);
    assert_eq!(ids(&uncapped).len(), 108);
    Ok(())
}
