mod common;

use axum::{Router, http::StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn path(params: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in params {
        query.append_pair(key, value);
    }
    format!("/api/v1/search?{}", query.finish())
}

async fn get(
    app: &Router,
    cookie: &str,
    params: &[(&str, &str)],
) -> TestResult<(StatusCode, Value)> {
    let (status, body) = request(app, "GET", &path(params), None, Some(cookie)).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

async fn page(app: &Router, cookie: &str, params: &[(&str, &str)]) -> TestResult<Value> {
    let (status, body) = get(app, cookie, params).await?;
    assert_eq!(status, StatusCode::OK, "{}: {body}", path(params));
    Ok(body)
}

fn inventory(body: &Value) -> TestResult<&Value> {
    body["categories"]
        .as_array()
        .ok_or("categories")?
        .iter()
        .find(|category| category["category"] == "inventory")
        .ok_or_else(|| "inventory category".into())
}

fn objects(body: &Value) -> TestResult<Vec<(String, String)>> {
    inventory(body)?["items"]
        .as_array()
        .ok_or("items")?
        .iter()
        .map(|item| {
            Ok((
                item["identity"]["object"]["object_type"]
                    .as_str()
                    .ok_or("type")?
                    .to_owned(),
                item["identity"]["object"]["object_id"]
                    .as_str()
                    .ok_or("id")?
                    .to_owned(),
            ))
        })
        .collect()
}

struct Fixtures {
    device: Uuid,
    vm: Uuid,
    site: Uuid,
    ip: Uuid,
    prefix: Uuid,
    tenant: Uuid,
    marker: String,
}

async fn fixtures(pool: &sqlx::PgPool) -> TestResult<Fixtures> {
    let suffix = common::unique_suffix();
    let marker = format!("searchsubject{suffix}");
    let (device, _) = common::seed_device(pool, &format!("subjects-{suffix}")).await?;
    let site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(device)
        .fetch_one(pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET description=$2 WHERE id=$1")
        .bind(device)
        .bind(&marker)
        .execute(pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET description=$2 WHERE id=$1")
        .bind(site)
        .bind(&marker)
        .execute(pool)
        .await?;
    let vm = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id) VALUES ($1,'{}',$2,'active','',$3,0,0,'','inherit',$4)")
        .bind(vm).bind(format!("subjects-vm-{suffix}")).bind(&marker).bind(site).execute(pool).await?;
    let tenant = Uuid::now_v7();
    sqlx::query("INSERT INTO tenancy_tenant (id,custom_field_data,name,slug,description,comments) VALUES ($1,'{}',$2,$2,$3,'')")
        .bind(tenant).bind(format!("subjects-tenant-{suffix}")).bind(&marker).execute(pool).await?;
    let ip = Uuid::now_v7();
    let prefix = Uuid::now_v7();
    let bytes = *ip.as_bytes();
    let address = format!("198.18.{}.{}/32", bytes[14], bytes[15]);
    let subnet = format!("198.19.{}.0/24", bytes[14]);
    sqlx::query("INSERT INTO ipam_ipaddress (id,custom_field_data,address,status,dns_name,description,comments) VALUES ($1,'{}',$2::inet,'active','',$3,'')")
        .bind(ip).bind(address).bind(&marker).execute(pool).await?;
    sqlx::query("INSERT INTO ipam_prefix (id,custom_field_data,prefix,status,is_pool,description,_children,_depth,mark_utilized,comments) VALUES ($1,'{}',$2::cidr,'active',false,$3,0,0,false,'')")
        .bind(prefix).bind(subnet).bind(&marker).execute(pool).await?;
    Ok(Fixtures {
        device,
        vm,
        site,
        ip,
        prefix,
        tenant,
        marker,
    })
}

async fn admin(app: &Router) -> TestResult<String> {
    common::login_and_get_cookie(app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "admin login".into())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_search_all_canonical_subjects_and_pagination() -> TestResult {
    let state = common::build_test_app_state().await?;
    let f = fixtures(&state.db_pool).await?;
    let pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state);
    let cookie = admin(&app).await?;
    let expected = [
        ("dcim.device", f.device),
        ("virtualization.virtualmachine", f.vm),
        ("dcim.site", f.site),
        ("ipam.ipaddress", f.ip),
        ("ipam.prefix", f.prefix),
        ("tenancy.tenant", f.tenant),
    ];
    let full = page(&app, &cookie, &[("q", &f.marker)]).await?;
    assert_eq!(inventory(&full)?["total"], 6);
    let all = objects(&full)?;
    for (kind, id) in expected {
        assert!(
            all.contains(&(kind.to_owned(), id.to_string())),
            "{kind}: {all:?}"
        );
        let filtered = page(&app, &cookie, &[("q", &f.marker), ("types", kind)]).await?;
        assert_eq!(inventory(&filtered)?["total"], 1);
        assert_eq!(objects(&filtered)?, vec![(kind.to_owned(), id.to_string())]);
    }
    // Every registered subject in one request: the dataset executes the whole
    // registry (not just the six pre-registry kinds) on PostgreSQL.
    let tokens = piping_inventory_domain::inventory::infrastructure::persistence::repositories::search_subjects::subjects()
        .map(|subject| subject.token)
        .collect::<Vec<_>>();
    assert_eq!(tokens.len(), 115, "registry completeness");
    let all_types = tokens.join(",");
    let result = page(&app, &cookie, &[("q", &f.marker), ("types", &all_types)]).await?;
    assert_eq!(inventory(&result)?["total"], 6);
    assert_eq!(objects(&result)?.len(), 6);

    // Collection-gated subject (admin holds the Inventory collection read): the
    // record is searchable through that gate, not excluded.
    let owner = Uuid::now_v7();
    let owner_name = format!("owner-{}", common::unique_suffix());
    sqlx::query("INSERT INTO users_owner (id,name,description) VALUES ($1,$2,'')")
        .bind(owner)
        .bind(&owner_name)
        .execute(&pool)
        .await?;
    let result = page(
        &app,
        &cookie,
        &[("q", &owner_name), ("types", "users.owner")],
    )
    .await?;
    assert_eq!(inventory(&result)?["total"], 1);
    assert_eq!(
        objects(&result)?,
        vec![("users.owner".to_owned(), owner.to_string())]
    );

    let mut paged = Vec::new();
    for offset in ["0", "2", "4"] {
        let result = page(
            &app,
            &cookie,
            &[("q", &f.marker), ("limit", "2"), ("offset", offset)],
        )
        .await?;
        assert_eq!(inventory(&result)?["total"], 6);
        paged.extend(objects(&result)?);
    }
    assert_eq!(paged, all);
    let past = page(&app, &cookie, &[("q", &f.marker), ("offset", "10000")]).await?;
    assert_eq!(inventory(&past)?["total"], 6);
    assert!(objects(&past)?.is_empty());
    let absent = format!("{} impossibleterm{}", f.marker, common::unique_suffix());
    assert_eq!(
        inventory(&page(&app, &cookie, &[("q", &absent)]).await?)?["total"],
        0
    );
    for (key, value) in [("limit", "101"), ("offset", "10001")] {
        assert_eq!(
            get(&app, &cookie, &[("q", &f.marker), (key, value)])
                .await?
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(
        get(&app, &cookie, &[("q", &"я".repeat(257))]).await?.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get(&app, &cookie, &[("q", "a b c d e f g h i j k l m n o p q")])
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_search_typed_fields_follow_site_applicability_and_restore() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let f = fixtures(&pool).await?;
    let suffix = common::unique_suffix();
    let site_type: Uuid =
        sqlx::query_scalar("INSERT INTO dcim_sitetype(name,slug) VALUES ($1,$1) RETURNING id")
            .bind(format!("search-type-{suffix}"))
            .fetch_one(&pool)
            .await?;
    sqlx::query("UPDATE dcim_site SET site_type_id=$2 WHERE id=$1")
        .bind(f.site)
        .bind(site_type)
        .execute(&pool)
        .await?;
    let (other_device, _) = common::seed_device(&pool, &format!("other-subject-{suffix}")).await?;
    let other_site: Uuid = sqlx::query_scalar("SELECT site_id FROM dcim_device WHERE id=$1")
        .bind(other_device)
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET site_type_id=$2 WHERE id=$1")
        .bind(other_site)
        .bind(site_type)
        .execute(&pool)
        .await?;
    let other_vm = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id) VALUES ($1,'{}',$2,'active','','',0,0,'','inherit',$3)")
        .bind(other_vm).bind(format!("other-vm-{suffix}")).bind(other_site).execute(&pool).await?;
    let number = format!("search_num_{suffix}");
    let date = format!("search_date_{suffix}");
    for (name, kind) in [(&number, "integer"), (&date, "date")] {
        let field: Uuid = sqlx::query_scalar(
            "INSERT INTO custom_field(name,field_type) VALUES ($1,$2) RETURNING id",
        )
        .bind(name)
        .bind(kind)
        .fetch_one(&pool)
        .await?;
        sqlx::query("INSERT INTO custom_field_object_type(custom_field_id,content_type_id) SELECT $1,id FROM inventory_content_type WHERE (app_label='dcim' AND model IN ('device','site')) OR (app_label='virtualization' AND model='virtualmachine')")
            .bind(field).execute(&pool).await?;
        sqlx::query("INSERT INTO custom_field_site_type_selector(custom_field_id,site_type_id) VALUES ($1,$2)").bind(field).bind(site_type).execute(&pool).await?;
    }
    // Longer than the generated 12-hex suffix, so names cannot satisfy this term.
    let numeric_value = 42_424_242_424_242_i64;
    let values = json!({&number:numeric_value,&date:"2032-04-19"});
    sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
        .bind(f.device)
        .bind(&values)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET custom_field_data=$2 WHERE id=$1")
        .bind(f.vm)
        .bind(&values)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET custom_field_data=$2 WHERE id=$1")
        .bind(f.site)
        .bind(&values)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_site SET custom_field_data=$2 WHERE id=$1")
        .bind(other_site)
        .bind(&values)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE dcim_device SET custom_field_data=$2 WHERE id=$1")
        .bind(other_device)
        .bind(&values)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET custom_field_data=$2 WHERE id=$1")
        .bind(other_vm)
        .bind(&values)
        .execute(&pool)
        .await?;
    let app = piping_backend::app::build_router(state);
    let cookie = admin(&app).await?;
    let numeric_filter =
        json!([{"field":format!("cf_{number}"),"op":"gte","value":40}]).to_string();
    let date_filter =
        json!([{"field":format!("cf_{date}"),"op":"gte","value":"2032-04-01"}]).to_string();
    let combined = json!([{"field":format!("cf_{number}"),"op":"gte","value":40},{"field":format!("cf_{date}"),"op":"gte","value":"2032-04-01"}]).to_string();
    for kind in ["dcim.device", "virtualization.virtualmachine", "dcim.site"] {
        for filter in [&numeric_filter, &date_filter, &combined] {
            let result = page(
                &app,
                &cookie,
                &[("q", &f.marker), ("types", kind), ("filters", filter)],
            )
            .await?;
            assert_eq!(inventory(&result)?["total"], 1, "{kind}: {result}");
        }
        let query = format!("{} {numeric_value}", f.marker);
        assert_eq!(
            inventory(&page(&app, &cookie, &[("q", &query), ("types", kind)]).await?)?["total"],
            1
        );
    }
    let invalid =
        json!([{"field":format!("cf_{number}"),"op":"gte","value":"not-a-number"}]).to_string();
    assert_eq!(
        get(&app, &cookie, &[("q", &f.marker), ("filters", &invalid)])
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    let unknown = json!([{"field":"cf_absent","op":"eq","value":1}]).to_string();
    assert_eq!(
        get(&app, &cookie, &[("q", &f.marker), ("filters", &unknown)])
            .await?
            .0,
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE dcim_site SET site_type_id=NULL WHERE id=$1")
        .bind(f.site)
        .execute(&pool)
        .await?;
    for kind in ["dcim.device", "virtualization.virtualmachine", "dcim.site"] {
        let result = page(
            &app,
            &cookie,
            &[("q", &f.marker), ("types", kind), ("filters", &combined)],
        )
        .await?;
        assert_eq!(inventory(&result)?["total"], 0);
        let query = format!("{} {numeric_value}", f.marker);
        assert_eq!(
            inventory(&page(&app, &cookie, &[("q", &query), ("types", kind)]).await?)?["total"],
            0
        );
        let result = page(&app, &cookie, &[("q", &f.marker), ("types", kind)]).await?;
        let snippets = inventory(&result)?["items"][0]["matches"]
            .as_array()
            .ok_or("matches")?;
        assert!(
            !snippets
                .iter()
                .any(|entry| entry["field"] == format!("cf_{number}")
                    || entry["field"] == format!("cf_{date}"))
        );
    }
    sqlx::query("UPDATE dcim_site SET site_type_id=$2 WHERE id=$1")
        .bind(f.site)
        .bind(site_type)
        .execute(&pool)
        .await?;
    for kind in ["dcim.device", "virtualization.virtualmachine", "dcim.site"] {
        let result = page(
            &app,
            &cookie,
            &[("q", &f.marker), ("types", kind), ("filters", &combined)],
        )
        .await?;
        assert_eq!(inventory(&result)?["total"], 1);
        let query = format!("{} {numeric_value}", f.marker);
        assert_eq!(
            inventory(&page(&app, &cookie, &[("q", &query), ("types", kind)]).await?)?["total"],
            1
        );
    }
    Ok(())
}

/// Representative non-registry families and the composed-label guard.
///
/// The six pre-registry kinds exercise the host/site projection; the other
/// subjects share the plain projection, so one seeded record per domain family
/// proves the descriptor fields, the label expression and the visibility filter
/// on real PostgreSQL. The termination case proves a composed label names its
/// parent only when the caller can read that parent.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn inventory_search_representative_families_and_composed_label_masking() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let marker = format!("family{suffix}");

    let tag = Uuid::now_v7();
    sqlx::query("INSERT INTO inventory_tag (id,name,slug) VALUES ($1,$2,$2)")
        .bind(tag)
        .bind(format!("tag-{marker}"))
        .execute(&pool)
        .await?;
    let contact = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tenancy_contact (id,custom_field_data,name,title,phone,email,address,comments,link,description) \
         VALUES ($1,'{}',$2,'','','','','','','')",
    )
    .bind(contact)
    .bind(format!("contact-{marker}"))
    .execute(&pool)
    .await?;
    let region = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO dcim_region (id,custom_field_data,name,slug,description,lft,rght,tree_id,level,comments) \
         VALUES ($1,'{}',$2,$2,'',1,2,1,0,'')",
    )
    .bind(region)
    .bind(format!("region-{marker}"))
    .execute(&pool)
    .await?;
    let vrf = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_vrf (id,custom_field_data,name,enforce_unique,description,comments) \
         VALUES ($1,'{}',$2,false,'','')",
    )
    .bind(vrf)
    .bind(format!("vrf-{marker}"))
    .execute(&pool)
    .await?;

    let provider = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_provider (id,custom_field_data,name,slug,comments,description) \
         VALUES ($1,'{}',$2,$2,'','')",
    )
    .bind(provider)
    .bind(format!("provider-{marker}"))
    .execute(&pool)
    .await?;
    let circuit_type = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuittype (id,custom_field_data,name,slug,description,color,comments) \
         VALUES ($1,'{}',$2,$2,'','ffffff','')",
    )
    .bind(circuit_type)
    .bind(format!("type-{marker}"))
    .execute(&pool)
    .await?;
    let cid = format!("cid-{marker}");
    let circuit = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuit (id,custom_field_data,cid,status,description,comments,provider_id,type_id) \
         VALUES ($1,'{}',$2,'active','','',$3,$4)",
    )
    .bind(circuit)
    .bind(&cid)
    .bind(provider)
    .bind(circuit_type)
    .execute(&pool)
    .await?;
    let termination = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuittermination \
         (id,mark_connected,term_side,xconnect_id,pp_info,description,circuit_id,custom_field_data) \
         VALUES ($1,false,'A','','',$2,$3,'{}')",
    )
    .bind(termination)
    .bind(&marker)
    .bind(circuit)
    .execute(&pool)
    .await?;

    let app = piping_backend::app::build_router(state);
    let admin = admin(&app).await?;
    for (token, id) in [
        ("extras.tag", tag),
        ("tenancy.contact", contact),
        ("dcim.region", region),
        ("ipam.vrf", vrf),
    ] {
        let result = page(&app, &admin, &[("q", &marker), ("types", token)]).await?;
        assert_eq!(
            inventory(&result)?["total"],
            1,
            "{token} must find its seeded record"
        );
        assert_eq!(objects(&result)?, vec![(token.to_owned(), id.to_string())]);
    }

    let result = page(
        &app,
        &admin,
        &[("q", &marker), ("types", "circuits.circuittermination")],
    )
    .await?;
    let label = inventory(&result)?["items"][0]["identity"]["object"]["label"]
        .as_str()
        .ok_or("label")?
        .to_owned();
    assert!(
        label.contains(&cid),
        "a readable parent must qualify the composed label, got {label:?}"
    );

    let scoped = Uuid::now_v7();
    let name = format!("family-user-{suffix}");
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(scoped)
        .bind(&name)
        .bind(format!("{name}@test.local"))
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(scoped)
        .bind(common::TEST_ADMIN_USERNAME)
        .execute(&pool)
        .await?;
    let subject = serde_json::json!([format!("user:{scoped}")]);
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"CONNECTION_TARGET\"]',$2,'[]')")
        .bind(format!("{name}-ct"))
        .bind(&subject)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,$3)")
        .bind(format!("{name}-inventory"))
        .bind(&subject)
        .bind(serde_json::json!([format!("inventory:{termination}")]))
        .execute(&pool)
        .await?;
    let cookie = common::login_and_get_cookie(&app, &name, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or("login failed")?;

    let hidden_parent = page(&app, &cookie, &[("q", &cid), ("types", "circuits.circuit")]).await?;
    assert_eq!(
        inventory(&hidden_parent)?["total"],
        0,
        "the scoped caller must not read the parent circuit"
    );
    let masked = page(
        &app,
        &cookie,
        &[("q", &marker), ("types", "circuits.circuittermination")],
    )
    .await?;
    assert_eq!(inventory(&masked)?["total"], 1);
    let label = inventory(&masked)?["items"][0]["identity"]["object"]["label"]
        .as_str()
        .ok_or("label")?;
    assert!(
        !label.contains(&cid),
        "a hidden parent must not contribute label text, got {label:?}"
    );
    Ok(())
}
