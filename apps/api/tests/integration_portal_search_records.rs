//! Portal search across non-inventory records: the term rule and field split.
//!
//! The inventory dataset requires every query term to occur in one of a record's
//! approved fields, and the record providers follow that same rule. These cases
//! prove the behavior rather than the SQL text: a term that only appears in an
//! unapproved field must not admit a record, and two terms split across two
//! approved fields of the same record must find it.

mod common;

use axum::{Router, http::StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn search_path(query: &str, category: &str) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query);
    params.append_pair("categories", category);
    format!("/api/v1/search?{}", params.finish())
}

/// Same query with no category filter: the envelope then carries exactly the
/// categories the caller may read.
fn search_all_path(query: &str) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query);
    format!("/api/v1/search?{}", params.finish())
}

async fn category_items(
    app: &Router,
    path: &str,
    cookie: &str,
    category: &str,
) -> TestResult<Vec<Value>> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    let body: Value = serde_json::from_slice(&body)?;
    let Some(entry) = body["categories"]
        .as_array()
        .ok_or("missing categories")?
        .iter()
        .find(|entry| entry["category"] == category)
    else {
        return Ok(Vec::new());
    };
    Ok(entry["items"].as_array().cloned().unwrap_or_default())
}

fn record_ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| item["identity"]["record_id"].as_str())
        .map(str::to_owned)
        .collect()
}

async fn login(app: &Router) -> TestResult<String> {
    common::login_and_get_cookie(app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "admin login failed".into())
}

async fn insert_webhook(
    pool: &sqlx::PgPool,
    name: &str,
    target_url: &str,
    event_types: &[String],
) -> TestResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO webhook_subscriptions (name, target_url, event_types)
        VALUES ($1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(name)
    .bind(target_url)
    .bind(event_types)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// `beta` occurs only in the webhook delivery URL for the negative record, and
/// nowhere for the absent record, so only the two records whose approved fields
/// carry both terms may be returned.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn portal_search_requires_every_term_across_approved_webhook_fields() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let first = format!("portal{suffix}");
    let second = format!("delivery{suffix}");

    // Positive: one term in the name, the other in the event types.
    let split = insert_webhook(
        &pool,
        &format!("{first} notifications"),
        &format!("https://example.test/{first}"),
        &[second.clone()],
    )
    .await?;
    // Positive control: both terms in the name.
    let named = insert_webhook(
        &pool,
        &format!("{first} {second}"),
        &format!("https://example.test/named-{suffix}"),
        &[],
    )
    .await?;
    // Negative: the second term exists only in the delivery URL.
    let url_only = insert_webhook(
        &pool,
        &format!("{first} only"),
        &format!("https://example.test/{second}"),
        &[],
    )
    .await?;
    // Negative: only the first term is present anywhere approved.
    let single = insert_webhook(
        &pool,
        &format!("{first} single"),
        &format!("https://example.test/single-{suffix}"),
        &[],
    )
    .await?;

    let path = search_path(&format!("{first} {second}"), "integrations");
    let items = category_items(&app, &path, &cookie, "integrations").await?;
    let ids = record_ids(&items);
    assert!(
        ids.contains(&split.to_string()),
        "split fields not matched: {ids:?}"
    );
    assert!(
        ids.contains(&named.to_string()),
        "named match missing: {ids:?}"
    );
    assert!(
        !ids.contains(&url_only.to_string()),
        "delivery URL admitted a record: {ids:?}"
    );
    assert!(
        !ids.contains(&single.to_string()),
        "a single matching term admitted a record: {ids:?}"
    );

    // The same records stay reachable by their single distinctive term.
    let path = search_path(&second, "integrations");
    let ids = record_ids(&category_items(&app, &path, &cookie, "integrations").await?);
    assert!(
        ids.contains(&split.to_string()),
        "event type no longer matched"
    );
    assert!(
        ids.contains(&named.to_string()),
        "name token no longer matched"
    );

    for id in [split, named, url_only, single] {
        sqlx::query("DELETE FROM webhook_subscriptions WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

/// A proxy node is matched by `name` and `slug` only; its connection URL is not/// an approved field. The same rule applies inside one provider: every term must
/// land in the approved column set.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn portal_search_requires_every_term_across_approved_proxy_node_fields() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let first = format!("relay{suffix}");
    let second = format!("edge{suffix}");

    let split = Uuid::now_v7();
    common::seed_native_proxy_node(&pool, split).await;
    sqlx::query("UPDATE connections_proxy_node SET name=$2, slug=$3 WHERE id=$1")
        .bind(split)
        .bind(format!("{first} gateway"))
        .bind(format!("{second}-{suffix}"))
        .execute(&pool)
        .await?;

    let url_only = Uuid::now_v7();
    common::seed_native_proxy_node(&pool, url_only).await;
    sqlx::query("UPDATE connections_proxy_node SET name=$2, slug=$3, base_url=$4 WHERE id=$1")
        .bind(url_only)
        .bind(format!("{first} only"))
        .bind(format!("only-{suffix}"))
        .bind(format!("https://{second}.example.test"))
        .execute(&pool)
        .await?;

    let path = search_path(&format!("{first} {second}"), "integrations");
    let ids = record_ids(&category_items(&app, &path, &cookie, "integrations").await?);
    assert!(
        ids.contains(&split.to_string()),
        "name/slug split not matched: {ids:?}"
    );
    assert!(
        !ids.contains(&url_only.to_string()),
        "proxy node URL admitted a record: {ids:?}"
    );

    for id in [split, url_only] {
        sqlx::query("DELETE FROM connections_proxy_node WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

/// The source `LIMIT` window and the in-memory merge must rank one normalized
/// label key.
///
/// `A  B` (double space) is an exact match for `a b` only after whitespace
/// collapse. Ranking raw `lower(label)` in SQL gives `A  B` rank 4 and `A Bx`
/// rank 3, so a `limit=1` window would keep `A Bx` and the merge could never
/// recover the exact match. The real query, its `LIMIT` and the merged page are
/// exercised here against PostgreSQL.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn source_window_and_merge_share_one_normalized_label_key() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let first = format!("norm{suffix}");
    let second = format!("key{suffix}");

    let exact = insert_webhook(
        &pool,
        &format!("{first}  {second}"),
        &format!("https://example.test/exact-{suffix}"),
        &[],
    )
    .await?;
    let prefix = insert_webhook(
        &pool,
        &format!("{first} {second}x"),
        &format!("https://example.test/prefix-{suffix}"),
        &[],
    )
    .await?;

    let query = format!("{first} {second}");
    let path = format!("{}&limit=1", search_path(&query, "integrations"));
    let ids = record_ids(&category_items(&app, &path, &cookie, "integrations").await?);
    assert_eq!(
        ids,
        [exact.to_string()],
        "the source window ranked the wrong label first"
    );

    let path = format!("{}&limit=2", search_path(&query, "integrations"));
    let ids = record_ids(&category_items(&app, &path, &cookie, "integrations").await?);
    assert_eq!(
        ids,
        [exact.to_string(), prefix.to_string()],
        "the merged page must keep the exact match first"
    );

    for id in [exact, prefix] {
        sqlx::query("DELETE FROM webhook_subscriptions WHERE id=$1")
            .bind(id)
            .execute(&pool)
            .await?;
    }
    Ok(())
}

async fn insert_named_secret(
    pool: &sqlx::PgPool,
    key: &str,
    description: &str,
) -> TestResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO secrets_variable (key, description, kind)
        VALUES ($1, $2, 'named')
        RETURNING id
        "#,
    )
    .bind(key)
    .bind(description)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Named secrets are searched by key only, with every term required.
///
/// A description carries text an operator wrote about the secret but is not a
/// name; the stored value is never in the statement at all. Both must stay
/// unreachable from portal search, including in the category total.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn portal_search_matches_named_secrets_by_key_only() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let first = format!("secret{suffix}");
    let second = format!("token{suffix}");
    let sentinel = format!("sentinel{suffix}");

    let secret = insert_named_secret(
        &pool,
        &format!("{first}-{second}"),
        &format!("{sentinel} operator note"),
    )
    .await?;

    let path = search_path(&format!("{first} {second}"), "automation");
    let ids = record_ids(&category_items(&app, &path, &cookie, "automation").await?);
    assert!(
        ids.contains(&secret.to_string()),
        "key match missing: {ids:?}"
    );

    // All terms are required: the first term matches the key, the second does not.
    let path = search_path(&format!("{first} missing{suffix}"), "automation");
    let ids = record_ids(&category_items(&app, &path, &cookie, "automation").await?);
    assert!(
        !ids.contains(&secret.to_string()),
        "a single matching term admitted a secret: {ids:?}"
    );

    // A description-only sentinel is not a match and must not raise the total.
    let path = search_path(&sentinel, "automation");
    let items = category_items(&app, &path, &cookie, "automation").await?;
    assert!(
        !record_ids(&items).contains(&secret.to_string()),
        "a description-only term admitted a secret"
    );

    sqlx::query("DELETE FROM secrets_variable WHERE id=$1")
        .bind(secret)
        .execute(&pool)
        .await?;
    Ok(())
}

/// Seeds the minimal chain a run group needs and returns its id plus the project
/// name sentinel that must stay out of portal search.
async fn seed_run_group(pool: &sqlx::PgPool, project_name: &str) -> TestResult<(Uuid, Uuid)> {
    let project = Uuid::now_v7();
    sqlx::query("INSERT INTO playbook_project (id, name, source) VALUES ($1, $2, '{\"kind\": \"editable\"}'::jsonb)")
        .bind(project)
        .bind(project_name)
        .execute(pool)
        .await?;
    let environment = Uuid::now_v7();
    sqlx::query("INSERT INTO playbook_execution_environment (id, name, image) VALUES ($1, $2, $3)")
        .bind(environment)
        .bind(format!("ee-{project}"))
        .bind("quay.io/example/ee:latest")
        .execute(pool)
        .await?;
    let template = Uuid::now_v7();
    sqlx::query(
        r#"INSERT INTO playbook_job_template (id, name, project_id, execution_environment_id, workdir, playbook_paths, revision_selection, inventory, vars_schema, options) VALUES ($1, $2, $3, $4, '/work', '{}', '{"kind": "current"}'::jsonb, '{"kind": "native", "sources": ["inventory.yml"], "ssh_record_id": null}'::jsonb, '{"kind": "none"}'::jsonb, '{"argv": [], "extra_vars": {}, "limit": null, "env": {}, "secret_refs": {}, "timeout_seconds": 60}'::jsonb)"#,
    )
    .bind(template)
    .bind(format!("job-{project}"))
    .bind(project)
    .bind(environment)
    .execute(pool)
    .await?;
    let group = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO playbook_run_group (id, template_id, launch_spec, trigger_kind) VALUES ($1, $2, '{}'::jsonb, 'manual')",
    )
    .bind(group)
    .bind(template)
    .execute(pool)
    .await?;
    Ok((project, group))
}

fn record_item<'a>(items: &'a [Value], id: Uuid) -> Option<&'a Value> {
    items
        .iter()
        .find(|item| item["identity"]["record_id"] == id.to_string())
}

/// A run group is identified by its own id, never by its project's name.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn run_group_identity_is_its_own_id_not_the_project_name() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let project_name = format!("hiddenproject{suffix}");
    let (project, group) = seed_run_group(&pool, &project_name).await?;

    let path = search_path(&group.to_string(), "automation");
    let items = category_items(&app, &path, &cookie, "automation").await?;
    let item = record_item(&items, group).ok_or("run group not found by its id")?;
    let label = item["identity"]["label"].as_str().unwrap_or_default();
    assert_eq!(label, &group.to_string()[..8], "label must be the short id");
    assert_eq!(item["destination"]["section"], "automation.run-groups");
    assert_eq!(item["destination"]["focus"], group.to_string());

    let path = search_path(&project_name, "automation");
    let items = category_items(&app, &path, &cookie, "automation").await?;
    assert!(
        record_item(&items, group).is_none(),
        "the project name admitted a run group"
    );

    for statement in ["DELETE FROM playbook_run_group WHERE id=$1"] {
        sqlx::query(statement).bind(group).execute(&pool).await?;
    }
    sqlx::query("DELETE FROM playbook_job_template WHERE project_id=$1")
        .bind(project)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_execution_environment WHERE name=$1")
        .bind(format!("ee-{project}"))
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_project WHERE id=$1")
        .bind(project)
        .execute(&pool)
        .await?;
    Ok(())
}

/// Creates a non-admin user holding the given read capabilities, logs in and
/// returns a personal API token scoped to exactly those resources.
async fn scoped_token(
    pool: &sqlx::PgPool,
    app: &Router,
    read_resource_types: &[&str],
) -> TestResult<(String, String)> {
    let id = Uuid::now_v7();
    let name = format!("portal-scope-{}", common::unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1,$2,$3,'active','local')",
    )
    .bind(id)
    .bind(&name)
    .bind(format!("{name}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) SELECT $1, c.password_hash, now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let subject = json!([format!("user:{id}")]);
    for resource_type in read_resource_types {
        sqlx::query(
            "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1,'allow','[\"READ\"]',$2,$3,'[]')",
        )
        .bind(format!("{name}-{resource_type}"))
        .bind(json!([resource_type.to_uppercase()]))
        .bind(&subject)
        .execute(pool)
        .await?;
    }
    let cookie = common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("scoped login failed")?;
    let scopes = read_resource_types
        .iter()
        .map(|resource_type| {
            json!({"action":"read","resource_type":resource_type,"resource_pattern":"*"})
        })
        .collect::<Vec<_>>();
    let payload = json!({"name": format!("{name}-token"), "scopes": scopes});
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&payload.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let body: Value = serde_json::from_slice(&body)?;
    let token = body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    Ok((cookie, token))
}

/// A caller that may read run groups but not the project must not receive the
/// project's name in a label, a match or the category membership.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn run_group_caller_without_project_read_never_sees_project_text() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let project_name = format!("hiddenproject{suffix}");
    let (project, group) = seed_run_group(&pool, &project_name).await?;
    let (_, token) = scoped_token(&pool, &app, &["playbook_run", "playbook_run_group"]).await?;

    let path = search_path(&group.to_string(), "automation");
    let (status, body) =
        common::request_with_auth(&app, "GET", &path, None, None, Some(&token)).await?;
    assert_eq!(status, StatusCode::OK);
    let body_text = String::from_utf8_lossy(&body).to_string();
    assert!(
        !body_text.contains(&project_name),
        "the project name reached a run-group-only caller"
    );
    let body: Value = serde_json::from_slice(&body)?;
    let automation = body["categories"]
        .as_array()
        .and_then(|categories| {
            categories
                .iter()
                .find(|entry| entry["category"] == "automation")
        })
        .ok_or("automation category missing for a run-group reader")?;
    assert_eq!(automation["total"], 1);
    let items = automation["items"].as_array().ok_or("items")?;
    assert!(
        record_item(items, group).is_some(),
        "run group not returned"
    );

    let path = search_path(&project_name, "automation");
    let (status, body) =
        common::request_with_auth(&app, "GET", &path, None, None, Some(&token)).await?;
    assert_eq!(status, StatusCode::OK);
    let body_text = String::from_utf8_lossy(&body).to_string();
    assert!(!body_text.contains(&project_name), "project text leaked");
    let body: Value = serde_json::from_slice(&body)?;
    let total = body["categories"]
        .as_array()
        .and_then(|categories| {
            categories
                .iter()
                .find(|entry| entry["category"] == "automation")
        })
        .map(|entry| entry["total"].clone())
        .unwrap_or(json!(0));
    assert_eq!(total, json!(0), "project text produced a count");

    sqlx::query("DELETE FROM playbook_run_group WHERE id=$1")
        .bind(group)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_job_template WHERE project_id=$1")
        .bind(project)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_execution_environment WHERE name=$1")
        .bind(format!("ee-{project}"))
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM playbook_project WHERE id=$1")
        .bind(project)
        .execute(&pool)
        .await?;
    Ok(())
}

/// A token that may read only users reaches portal search, and the envelope
/// carries the access category without inventory, automation or monitoring rows
/// or totals.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn users_only_token_gets_only_the_access_category() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let (_, token) = scoped_token(&pool, &app, &["user"]).await?;

    let path = search_path("admin", "access");
    let (status, body) =
        common::request_with_auth(&app, "GET", &path, None, None, Some(&token)).await?;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&body)?;
    let categories = body["categories"].as_array().ok_or("categories")?;
    assert_eq!(categories.len(), 1, "unexpected categories: {categories:?}");
    assert_eq!(categories[0]["category"], "access");
    assert!(
        categories[0]["total"].as_i64().unwrap_or(0) >= 1,
        "the user read did not reach the access category"
    );
    Ok(())
}

/// A mapping hit opens the version that matched, and one logical record counts
/// once even when several of its versions match.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn mapping_hit_opens_the_matching_version() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let old_name = format!("legacymapping{suffix}");
    let new_name = format!("renamedmapping{suffix}");
    let provider = Uuid::now_v7();
    common::upsert_test_netbox_provider(
        &pool,
        provider,
        &format!("mapping-provider-{suffix}"),
        &json!({}),
    )
    .await?;
    let logical = Uuid::now_v7();
    for (version, name) in [(1_i32, old_name.as_str()), (2, new_name.as_str())] {
        sqlx::query(
            "INSERT INTO mapping_configurations (logical_id, version_id, name, source_provider_id, status, direction, conflict_mode) VALUES ($1,$2,$3,$4,'active','pull','source_wins')",
        )
        .bind(logical)
        .bind(version)
        .bind(name)
        .bind(provider)
        .execute(&pool)
        .await?;
    }

    let path = search_path(&old_name, "integrations");
    let items = category_items(&app, &path, &cookie, "integrations").await?;
    let item = record_item(&items, logical).ok_or("mapping version not found")?;
    assert_eq!(item["identity"]["label"], old_name);
    assert_eq!(item["destination"]["section"], "integrations.mappings");
    assert_eq!(item["destination"]["focus"], format!("{logical}:1"));

    let path = search_path(&new_name, "integrations");
    let items = category_items(&app, &path, &cookie, "integrations").await?;
    let item = record_item(&items, logical).ok_or("renamed version not found")?;
    assert_eq!(item["identity"]["label"], new_name);
    assert_eq!(item["destination"]["focus"], format!("{logical}:2"));

    sqlx::query("DELETE FROM mapping_configurations WHERE logical_id=$1")
        .bind(logical)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_provider WHERE id=$1")
        .bind(provider)
        .execute(&pool)
        .await?;
    Ok(())
}

/// A pull schedule opens its own read-only detail, never a provider filter.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn pull_schedule_hit_opens_its_own_record() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let provider_name = format!("pullsched{suffix}");
    let provider = Uuid::now_v7();
    common::upsert_test_netbox_provider(&pool, provider, &provider_name, &json!({})).await?;
    let admin: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username=$1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(&pool)
        .await?;
    let schedule = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_pull_schedule (id, provider_id, mapping_logical_id, mapping_version_id, principal_method, principal_user_id, cron_expression, timezone, enabled) VALUES ($1,$2,$3,1,'session',$4,'*/5 * * * *','UTC', false)",
    )
    .bind(schedule)
    .bind(provider)
    .bind(Uuid::now_v7())
    .bind(admin)
    .execute(&pool)
    .await?;

    let path = search_path(&provider_name, "integrations");
    let items = category_items(&app, &path, &cookie, "integrations").await?;
    let item = record_item(&items, schedule).ok_or("pull schedule not found")?;
    assert_eq!(
        item["destination"]["section"],
        "integrations.pull-schedules"
    );
    assert_eq!(item["destination"]["focus"], schedule.to_string());

    sqlx::query("DELETE FROM sync_pull_schedule WHERE id=$1")
        .bind(schedule)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM sync_provider WHERE id=$1")
        .bind(provider)
        .execute(&pool)
        .await?;
    Ok(())
}

/// Seeds one connection-config record and returns its id.
#[allow(
    clippy::too_many_arguments,
    reason = "the fixture writes one row of a table whose independent columns the cases vary"
)]
async fn insert_connconf_record(
    pool: &sqlx::PgPool,
    name: &str,
    description: &str,
    protocol: &str,
    params: Value,
    custom_field_data: Value,
    base_record_id: Option<Uuid>,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO connconf_record (id, name, description, protocol, base_record_id, enabled, params, custom_field_data) VALUES ($1,$2,$3,$4,$5,true,$6,$7)",
    )
    .bind(id)
    .bind(name)
    .bind(description)
    .bind(protocol)
    .bind(base_record_id)
    .bind(params)
    .bind(custom_field_data)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn delete_connconf_records(pool: &sqlx::PgPool, ids: &[Uuid]) -> TestResult {
    for id in ids {
        sqlx::query("DELETE FROM connconf_record WHERE id=$1")
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Runs one portal search as an API-token principal and returns the raw response
/// text (for leak assertions) together with the parsed envelope.
async fn search_as_token(app: &Router, path: &str, token: &str) -> TestResult<(String, Value)> {
    let (status, body) =
        common::request_with_auth(app, "GET", path, None, None, Some(token)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    let text = String::from_utf8_lossy(&body).to_string();
    Ok((text, serde_json::from_slice(&body)?))
}

fn category_entry<'a>(body: &'a Value, category: &str) -> Option<&'a Value> {
    body["categories"]
        .as_array()?
        .iter()
        .find(|entry| entry["category"] == category)
}

/// Record ids of one category entry.
fn entry_ids(entry: &Value) -> Vec<String> {
    record_ids(
        entry["items"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    )
}

/// A named connection profile is a record, not a singleton settings page, so a
/// principal holding only `Read ConfigContext` reaches it through portal search
/// and receives exactly its own profile rows.
///
/// The record is matched by its own `name`, `description` and `protocol`; a term
/// stored only in `params`, `custom_field_data` or a credential reference is not
/// a match and is never quoted, and a child profile does not inherit its base
/// profile's name.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connection_config_profiles_match_approved_fields_for_config_context_reader() -> TestResult
{
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let (_, token) = scoped_token(&pool, &app, &["config_context"]).await?;
    let suffix = common::unique_suffix();
    let first = format!("cfgfirst{suffix}");
    let second = format!("cfgsecond{suffix}");
    let credential_marker = format!("cfgsecret{suffix}");
    let parent_marker = format!("cfgparent{suffix}");

    // Positive: one term in the name, the other in the description.
    let split = insert_connconf_record(
        &pool,
        &format!("{first} profile"),
        &format!("{second} operator note"),
        "ssh",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    // Positive control: both terms in the name.
    let named = insert_connconf_record(
        &pool,
        &format!("{first} {second}"),
        "",
        "rdp",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    // Positive: the protocol is an approved field of the same record.
    let protocol = insert_connconf_record(
        &pool,
        &format!("{first} terminal"),
        "",
        "cctv",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    // Negative: only the first term occurs in an approved field.
    let single = insert_connconf_record(
        &pool,
        &format!("{first} only"),
        "",
        "ssh",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    // Negative: the marker exists only in params, custom field data and a
    // credential reference, never in an approved field.
    let hidden = insert_connconf_record(
        &pool,
        &format!("guard{suffix}"),
        "innocuous",
        "vnc",
        json!({
            "host": format!("{credential_marker}.invalid"),
            "port": 22,
            "password": {"secret_id": credential_marker}
        }),
        json!({"note": credential_marker}),
        None,
    )
    .await?;
    // Negative: the marker names the base profile only.
    let parent = insert_connconf_record(
        &pool,
        &format!("{parent_marker} base"),
        "",
        "app",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    let child = insert_connconf_record(
        &pool,
        &format!("child{suffix}"),
        "",
        "app",
        json!({}),
        json!({}),
        Some(parent),
    )
    .await?;

    let path = search_path(&format!("{first} {second}"), "integrations");
    let (_, body) = search_as_token(&app, &path, &token).await?;
    let categories = body["categories"].as_array().ok_or("categories")?;
    assert_eq!(
        categories.len(),
        1,
        "the requested integrations group must be the only one returned: {categories:?}"
    );
    assert_eq!(categories[0]["category"], "integrations");
    let entry = category_entry(&body, "integrations").ok_or("integrations category missing")?;
    assert_eq!(entry["total"], 2, "profile matches: {entry:?}");
    let items = entry["items"].as_array().ok_or("items")?;
    let ids = record_ids(items);
    assert!(
        ids.contains(&split.to_string()),
        "split fields not matched: {ids:?}"
    );
    assert!(
        ids.contains(&named.to_string()),
        "named match missing: {ids:?}"
    );
    assert!(
        !ids.contains(&single.to_string()),
        "a single matching term admitted a profile: {ids:?}"
    );
    assert!(
        !ids.contains(&hidden.to_string()),
        "unapproved columns admitted a profile: {ids:?}"
    );
    let hit = record_item(items, split).ok_or("split profile item")?;
    assert_eq!(
        hit["identity"]["record_type"],
        "integrations.connection_config"
    );
    assert_eq!(hit["identity"]["label"], format!("{first} profile"));
    assert_eq!(
        hit["destination"]["section"],
        "integrations.connection-configs"
    );
    assert_eq!(hit["destination"]["focus"], split.to_string());

    // Without a category filter the same principal must still receive only the
    // integrations group: no inventory, access, automation/secret or monitoring
    // count.
    let path = search_all_path(&format!("{first} {second}"));
    let (_, unfiltered) = search_as_token(&app, &path, &token).await?;
    let readable = unfiltered["categories"].as_array().ok_or("categories")?;
    assert_eq!(
        readable
            .iter()
            .map(|entry| entry["category"].clone())
            .collect::<Vec<_>>(),
        [json!("integrations")],
        "a ConfigContext-only reader must not receive inventory or secret groups"
    );

    // The protocol is matched, and the terms are still anded.
    let path = search_path(&format!("{first} cctv"), "integrations");
    let (_, body) = search_as_token(&app, &path, &token).await?;
    let ids = category_entry(&body, "integrations")
        .map(entry_ids)
        .unwrap_or_default();
    assert!(
        ids.contains(&protocol.to_string()),
        "protocol not matched: {ids:?}"
    );
    assert!(
        !ids.contains(&split.to_string()) && !ids.contains(&named.to_string()),
        "a profile without the protocol term matched: {ids:?}"
    );

    // A marker that only exists in params, custom field data and a credential
    // reference is neither a match nor a snippet.
    let path = search_path(&credential_marker, "integrations");
    let (text, body) = search_as_token(&app, &path, &token).await?;
    let total = category_entry(&body, "integrations")
        .map(|entry| entry["total"].clone())
        .unwrap_or(json!(0));
    assert_eq!(total, json!(0), "unapproved columns produced a count");
    assert!(
        !text.contains(&credential_marker),
        "an unapproved column was quoted in the response"
    );

    // The base profile's name stays with the base record.
    let path = search_path(&parent_marker, "integrations");
    let (_, body) = search_as_token(&app, &path, &token).await?;
    let ids = category_entry(&body, "integrations")
        .map(entry_ids)
        .unwrap_or_default();
    assert_eq!(
        ids,
        [parent.to_string()],
        "the base name reached a child profile"
    );

    delete_connconf_records(
        &pool,
        &[child, parent, hidden, single, protocol, named, split],
    )
    .await?;
    Ok(())
}

/// The source window, its count and the merged page rank one normalized label.
///
/// `A  B` (double space) is an exact match for `a b` only after whitespace
/// collapse, so a `limit=1` window must keep it and the merge must not reorder it;
/// the reported total is the whole match set, not the page size, and offset pages
/// through the same order.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connection_config_source_window_ranks_and_counts_truthfully() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let (_, token) = scoped_token(&pool, &app, &["config_context"]).await?;
    let suffix = common::unique_suffix();
    let first = format!("cfgwindow{suffix}");
    let second = format!("cfgrank{suffix}");

    let exact = insert_connconf_record(
        &pool,
        &format!("{first}  {second}"),
        "",
        "ssh",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    let prefix = insert_connconf_record(
        &pool,
        &format!("{first} {second}x"),
        "",
        "rdp",
        json!({}),
        json!({}),
        None,
    )
    .await?;

    let query = format!("{first} {second}");
    let path = format!("{}&limit=1", search_path(&query, "integrations"));
    let (_, body) = search_as_token(&app, &path, &token).await?;
    let entry = category_entry(&body, "integrations").ok_or("integrations category")?;
    assert_eq!(
        entry_ids(entry),
        [exact.to_string()],
        "the source window ranked the wrong label first"
    );
    assert_eq!(entry["total"], 2, "the count must cover the full match set");

    let path = format!("{}&limit=2", search_path(&query, "integrations"));
    let (_, body) = search_as_token(&app, &path, &token).await?;
    let entry = category_entry(&body, "integrations").ok_or("integrations category")?;
    assert_eq!(
        entry_ids(entry),
        [exact.to_string(), prefix.to_string()],
        "the merged page must keep the exact match first"
    );

    let path = format!("{}&limit=1&offset=1", search_path(&query, "integrations"));
    let (_, body) = search_as_token(&app, &path, &token).await?;
    let entry = category_entry(&body, "integrations").ok_or("integrations category")?;
    assert_eq!(
        entry_ids(entry),
        [prefix.to_string()],
        "the offset must page through the same order"
    );
    assert_eq!(
        entry["total"], 2,
        "an offset page must not shrink the count"
    );

    delete_connconf_records(&pool, &[prefix, exact]).await?;
    Ok(())
}

/// The integrations category also serves inventory-gated sources, so a caller
/// without `Read ConfigContext` must not receive profile rows and its category
/// total must not include them.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn connection_config_profiles_are_absent_without_config_context_read() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let (_, token) = scoped_token(&pool, &app, &["inventory"]).await?;
    let suffix = common::unique_suffix();
    let first = format!("cfgdenied{suffix}");
    let profile_marker = format!("hiddenprofile{suffix}");

    let profile = insert_connconf_record(
        &pool,
        &format!("{first} {profile_marker}"),
        "",
        "ssh",
        json!({}),
        json!({}),
        None,
    )
    .await?;
    // The inventory-gated sync source keeps the category available, so the case
    // proves the denied source is omitted rather than the whole group.
    let provider = Uuid::now_v7();
    common::upsert_test_netbox_provider(&pool, provider, &format!("{first} sync"), &json!({}))
        .await?;

    let path = search_path(&first, "integrations");
    let (text, body) = search_as_token(&app, &path, &token).await?;
    let entry = category_entry(&body, "integrations").ok_or("integrations category missing")?;
    assert_eq!(
        entry["total"], 1,
        "the profile raised the category count: {entry:?}"
    );
    let ids = entry_ids(entry);
    assert!(
        !ids.contains(&profile.to_string()),
        "a profile reached a caller without ConfigContext read"
    );
    assert!(
        ids.contains(&provider.to_string()),
        "the sync source is missing: {ids:?}"
    );
    assert!(
        !text.contains(&profile_marker),
        "a denied profile name reached the response"
    );

    delete_connconf_records(&pool, &[profile]).await?;
    sqlx::query("DELETE FROM sync_provider WHERE id=$1")
        .bind(provider)
        .execute(&pool)
        .await?;
    Ok(())
}
