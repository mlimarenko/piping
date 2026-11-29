//! List endpoints filter on the same identity columns the portal search uses.
//!
//! Every case asks the real handler: the record sits beyond the first unfiltered
//! page, so a filter applied after paging would miss it, and `total` must be the
//! filtered count rather than the unfiltered table.

mod common;

use axum::{Router, http::StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request};
use serde_json::Value;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn login(app: &Router) -> TestResult<String> {
    common::login_and_get_cookie(app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "admin login failed".into())
}

async fn page(app: &Router, path: &str, cookie: &str) -> TestResult<Value> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {path}: {}",
        String::from_utf8_lossy(&body)
    );
    Ok(serde_json::from_slice(&body)?)
}

fn names(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The provider list is paged at 100 by default; the target is seeded last by
/// name, so only a pre-paging filter can return it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn provider_list_filters_before_paging_and_ignores_the_config_document() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let target = format!("zzz-needle-{suffix}");
    let sentinel = format!("sentinel-{suffix}");

    // The provider list is identity-bearing: every fixture row starts its own
    // durable domain and inventory source identity in the same statement, so the
    // bulk seed stays batched and the target keeps its raw config document.
    sqlx::query(
        r#"
        WITH seed AS (
            SELECT uuidv7() AS id,
                   format('bulk-%s-%s', $1, series) AS name,
                   '{}'::jsonb AS config
            FROM generate_series(1, 120) AS series
            UNION ALL
            SELECT uuidv7(), $2::text, $3::jsonb
        ),
        domain AS (
            INSERT INTO sync_domain (id, name)
            SELECT id, name FROM seed
            RETURNING id, name
        ),
        source_identity AS (
            INSERT INTO service_principal (name, slug, description, kind, owner_domain_id)
            SELECT left(COALESCE(NULLIF(btrim(domain.name), ''), 'sync domain'), 150)
                       || ' [' || replace(domain.id::text, '-', '') || ']',
                   'sync-' || replace(domain.id::text, '-', ''),
                   'Inventory source principal for sync domain ' || domain.id::text,
                   'inventory_source',
                   domain.id
            FROM domain
            RETURNING id, owner_domain_id
        )
        INSERT INTO sync_provider
            (id, domain_id, name, provider_type, config, is_enabled, service_principal_id)
        SELECT seed.id, domain.id, seed.name, 'netbox', seed.config, true, source_identity.id
        FROM seed
        JOIN domain ON domain.id = seed.id
        JOIN source_identity ON source_identity.owner_domain_id = domain.id
        "#,
    )
    .bind(&suffix)
    .bind(&target)
    .bind(serde_json::json!({"url": format!("https://{sentinel}.example.test")}))
    .execute(&pool)
    .await?;

    let path = format!("/api/v1/providers?search={target}");
    let body = page(&app, &path, &cookie).await?;
    assert_eq!(names(&body), [target.clone()], "target beyond page one");
    assert_eq!(body["total"], 1, "total must be the filtered count");

    let path = format!("/api/v1/providers?search={sentinel}");
    let body = page(&app, &path, &cookie).await?;
    assert_eq!(body["total"], 0, "the config document is not an identity");
    assert!(names(&body).is_empty());

    sqlx::query("DELETE FROM sync_provider WHERE name LIKE $1 OR name = $2")
        .bind(format!("bulk-{suffix}-%"))
        .bind(&target)
        .execute(&pool)
        .await?;
    // The seed created one durable domain and source identity per provider row;
    // remove them with the fixtures so a shared test database stays clean.
    sqlx::query(
        "DELETE FROM service_principal WHERE owner_domain_id IN \
         (SELECT id FROM sync_domain WHERE name LIKE $1 OR name = $2)",
    )
    .bind(format!("bulk-{suffix}-%"))
    .bind(&target)
    .execute(&pool)
    .await?;
    sqlx::query("DELETE FROM sync_domain WHERE name LIKE $1 OR name = $2")
        .bind(format!("bulk-{suffix}-%"))
        .bind(&target)
        .execute(&pool)
        .await?;
    Ok(())
}

/// Job templates are paged at 50 by default; the target is last by name.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn job_template_list_filters_before_paging() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let project = Uuid::now_v7();
    let environment = Uuid::now_v7();
    let target = format!("zzz-needle-{suffix}");

    sqlx::query("INSERT INTO playbook_project (id, name, source) VALUES ($1, $2, '{\"kind\": \"editable\"}'::jsonb)")
        .bind(project)
        .bind(format!("list-project-{suffix}"))
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO playbook_execution_environment (id, name, image) VALUES ($1, $2, $3)")
        .bind(environment)
        .bind(format!("list-ee-{suffix}"))
        .bind("quay.io/example/ee:latest")
        .execute(&pool)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO playbook_job_template
            (name, project_id, execution_environment_id, workdir, playbook_paths,
             revision_selection, inventory, vars_schema, options)
        SELECT format('bulk-%s-%s', $1, series), $2, $3, '/work', '{}',
               '{"kind": "current"}'::jsonb,
               '{"kind": "native", "sources": ["inventory.yml"], "ssh_record_id": null}'::jsonb,
               '{"kind": "none"}'::jsonb, '{"argv": [], "extra_vars": {}, "limit": null, "env": {}, "secret_refs": {}, "timeout_seconds": 60}'::jsonb
        FROM generate_series(1, 60) AS series
        "#,
    )
    .bind(&suffix)
    .bind(project)
    .bind(environment)
    .execute(&pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO playbook_job_template (name, project_id, execution_environment_id, workdir, playbook_paths, revision_selection, inventory, vars_schema, options) VALUES ($1, $2, $3, '/work', '{}', '{"kind": "current"}'::jsonb, '{"kind": "native", "sources": ["inventory.yml"], "ssh_record_id": null}'::jsonb, '{"kind": "none"}'::jsonb, '{"argv": [], "extra_vars": {}, "limit": null, "env": {}, "secret_refs": {}, "timeout_seconds": 60}'::jsonb)"#,
    )
    .bind(&target)
    .bind(project)
    .bind(environment)
    .execute(&pool)
    .await?;

    // Baseline: the unfiltered page must answer before the focus is added.
    let baseline = page(&app, "/api/v1/playbooks/job-templates", &cookie).await?;
    assert!(baseline["total"].as_i64().unwrap_or(0) > 50);
    let path = format!("/api/v1/playbooks/job-templates?search={target}");
    let body = page(&app, &path, &cookie).await?;
    assert_eq!(names(&body), [target.clone()], "target beyond page one");
    assert_eq!(body["total"], 1);

    for (endpoint, name) in [
        (
            "/api/v1/playbooks/projects",
            format!("list-project-{suffix}"),
        ),
        (
            "/api/v1/playbooks/execution-environments",
            format!("list-ee-{suffix}"),
        ),
        ("/api/v1/playbooks/job-templates", target.clone()),
    ] {
        let filtered = page(
            &app,
            &format!("{endpoint}?search={name}&limit=1&offset=0"),
            &cookie,
        )
        .await?;
        assert_eq!(names(&filtered), [name.clone()]);
        assert_eq!(filtered["total"], 1);
        let empty = page(
            &app,
            &format!("{endpoint}?search={name}&limit=1&offset=1"),
            &cookie,
        )
        .await?;
        assert!(names(&empty).is_empty());
        assert_eq!(
            empty["total"], 1,
            "{endpoint}: an empty page must retain the filtered count"
        );

        let first = page(&app, &format!("{endpoint}?limit=1"), &cookie).await?;
        let total = first["total"].as_u64().ok_or("missing list total")?;
        assert!(total > 0);
        let empty = page(&app, &format!("{endpoint}?limit=1&offset={total}"), &cookie).await?;
        assert!(names(&empty).is_empty());
        assert_eq!(
            empty["total"], first["total"],
            "{endpoint}: an empty page must retain the unfiltered count"
        );
    }

    sqlx::query("DELETE FROM playbook_job_template WHERE project_id=$1")
        .bind(project)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_execution_environment WHERE id=$1")
        .bind(environment)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_project WHERE id=$1")
        .bind(project)
        .execute(&pool)
        .await?;
    Ok(())
}

/// A caller without the read capability is denied even when it asks with a
/// filter, and an anonymous request stays 401.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn list_search_keeps_the_read_denial() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();

    let id = Uuid::now_v7();
    let name = format!("list-denied-{}", common::unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1,$2,$3,'active','local')",
    )
    .bind(id)
    .bind(&name)
    .bind(format!("{name}@test.local"))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) SELECT $1, c.password_hash, now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(&pool)
    .await?;
    let cookie = common::login_and_get_cookie(&app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("denied login failed")?;

    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/playbooks/job-templates?search=needle",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/playbooks/service-principals?search=needle",
        None,
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    Ok(())
}

/// The service-principal list exposes the settings identity only.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn service_principal_list_excludes_unsafe_fields() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let name = format!("principal-{suffix}");

    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO service_principal (name, slug, description, metadata, kind) VALUES ($1, $2, $3, $4, 'playbook') RETURNING id",
    )
    .bind(&name)
    .bind(format!("principal-{suffix}"))
    .bind(format!("description for {suffix}"))
    .bind(serde_json::json!({"token_hint": format!("secret-{suffix}")}))
    .fetch_one(&pool)
    .await?;

    let path = format!("/api/v1/playbooks/service-principals?search={name}");
    let body = page(&app, &path, &cookie).await?;
    assert_eq!(body["total"], 1);
    let items = body["items"].as_array().ok_or("items")?;
    assert_eq!(items.len(), 1);
    let item = items[0].as_object().ok_or("item object")?;
    let mut keys = item.keys().cloned().collect::<Vec<_>>();
    keys.sort();
    assert_eq!(keys, ["description", "id", "name", "status"]);
    assert_eq!(item["id"], id.to_string());
    let body_text = serde_json::to_string(&body)?;
    assert!(
        !body_text.contains(&format!("secret-{suffix}")),
        "metadata leaked"
    );

    sqlx::query("DELETE FROM service_principal WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn playbook_principal_visibility_excludes_inventory_sources() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let first = format!("pagetotal{suffix}a");
    let second = format!("pagetotal{suffix}b");

    let mut ids = Vec::new();
    for name in [&first, &second] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO service_principal (name, slug, kind) VALUES ($1, $1, 'playbook') RETURNING id",
        )
        .bind(name)
        .fetch_one(&pool)
        .await?;
        ids.push(id);
    }

    let search = format!("pagetotal{suffix}");
    let domain = Uuid::now_v7();
    let source_name = format!("{search}source");
    let source: Uuid = sqlx::query_scalar(
        "WITH domain AS (INSERT INTO sync_domain (id,name) VALUES ($1,$2) RETURNING id) \
         INSERT INTO service_principal (name,slug,kind,owner_domain_id) \
         SELECT $2,$2,'inventory_source',id FROM domain RETURNING id",
    )
    .bind(domain)
    .bind(&source_name)
    .fetch_one(&pool)
    .await?;
    let path = format!("/api/v1/playbooks/service-principals?search={search}");
    let body = page(&app, &path, &cookie).await?;
    assert_eq!(names(&body), [first, second]);
    assert_eq!(body["total"], 2);
    let path = format!("/api/v1/playbooks/service-principals?search={search}&limit=1&offset=2");
    let body = page(&app, &path, &cookie).await?;
    assert_eq!(body["total"], 2, "empty page lost the filtered total");
    assert!(
        names(&body).is_empty(),
        "offset past the matches must be empty"
    );

    let path = format!("/api/v1/search?q={search}&categories=automation");
    let body = page(&app, &path, &cookie).await?;
    let results = body["categories"]
        .as_array()
        .ok_or("search categories")?
        .iter()
        .find(|category| category["category"] == "automation")
        .and_then(|category| category["items"].as_array())
        .ok_or("automation search results")?;
    let mut search_ids = results
        .iter()
        .filter(|item| item["identity"]["record_type"] == "automation.service_principal")
        .map(|item| {
            let id = item["identity"]["record_id"]
                .as_str()
                .ok_or("search record id")?;
            Uuid::parse_str(id).map_err(|_| "invalid search record id")
        })
        .collect::<Result<Vec<_>, _>>()?;
    search_ids.sort_unstable();
    ids.sort_unstable();
    assert_eq!(search_ids, ids);

    for id in ids.into_iter().chain([source]) {
        sqlx::query("DELETE FROM service_principal WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    sqlx::query("DELETE FROM sync_domain WHERE id=$1")
        .bind(domain)
        .execute(&pool)
        .await?;
    Ok(())
}
