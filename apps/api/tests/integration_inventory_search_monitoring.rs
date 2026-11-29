mod common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use chrono::{Duration, Utc};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request};
use piping_monitoring::application::{
    latest_scalar::{LatestScalar, ScalarKey, generation, write},
    poller::poll_observability_list_metrics,
};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
struct Provider {
    calls: Arc<AtomicUsize>,
    queries: Arc<Mutex<Vec<Option<String>>>>,
    host: Uuid,
}

// Longer than fixture hex suffixes, so numeric prefixes cannot match host or relation names.
const LIFECYCLE_METRIC_VALUE: f64 = 42_424_242_424_242.5;

async fn vector(
    State(provider): State<Provider>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    provider.calls.fetch_add(1, Ordering::SeqCst);
    let query = params.get("query").cloned();
    provider
        .queries
        .lock()
        .expect("provider query lock")
        .push(query.clone());
    if query.as_deref() != Some("up") {
        return Json(json!({"status":"success","data":{"resultType":"vector","result":[]}}));
    }
    Json(
        json!({"status":"success","data":{"resultType":"vector","result":[{
            "metric":{"piping_target_id":provider.host.to_string()},"value":[Utc::now().timestamp(),LIFECYCLE_METRIC_VALUE.to_string()]
        }]}}),
    )
}

#[derive(Clone)]
enum ProviderReply {
    Vector(Vec<Value>),
    Error,
    Timeout,
}

async fn controlled_vector(
    State((reply, calls)): State<(Arc<Mutex<ProviderReply>>, Arc<AtomicUsize>)>,
) -> (StatusCode, Json<Value>) {
    calls.fetch_add(1, Ordering::SeqCst);
    let reply = reply.lock().expect("provider reply lock").clone();
    match reply {
        ProviderReply::Vector(result) => (
            StatusCode::OK,
            Json(json!({"status":"success","data":{"resultType":"vector","result":result}})),
        ),
        ProviderReply::Error => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"status":"error"})),
        ),
        ProviderReply::Timeout => std::future::pending().await,
    }
}

async fn poll(state: &piping_backend::app::AppState) -> TestResult {
    let mut config = state.settings.monitoring.clone();
    config.default_set_fallback_enabled = false;
    poll_observability_list_metrics(
        &state.db_pool,
        &state.redis,
        &state.repositories.discovery,
        state.services.secret_store.as_ref(),
        &config,
    )
    .await?;
    Ok(())
}

async fn scalar_row(
    pool: &sqlx::PgPool,
    host: Uuid,
    metric: Uuid,
) -> TestResult<Option<(f64, chrono::DateTime<Utc>, chrono::DateTime<Utc>)>> {
    Ok(sqlx::query_as("SELECT number_value,observed_at,expires_at FROM monitoring_latest_scalar WHERE device_id=$1 AND metric_query_id=$2")
        .bind(host).bind(metric).fetch_optional(pool).await?)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn poller_scalar_provider_boundaries() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = &state.db_pool;
    let suffix = common::unique_suffix();
    let (host, _) = common::seed_device(pool, &format!("scalar-boundary-{suffix}")).await?;
    let reply = Arc::new(Mutex::new(ProviderReply::Vector(vec![])));
    let calls = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let provider_state = (reply.clone(), calls.clone());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/api/v1/query", get(controlled_vector))
                .with_state(provider_state),
        )
        .await
    });
    let source = Uuid::now_v7();
    let set = Uuid::now_v7();
    let metric = Uuid::now_v7();
    sqlx::query("INSERT INTO monitoring_query_source (id,name,slug,query_url,timeout_ms,options) VALUES ($1,$2,$2,$3,100,$4)")
        .bind(source).bind(format!("boundary-source-{suffix}")).bind(format!("http://{address}/api/v1/query")).bind(json!({"allow_private_ips":["127.0.0.1"]})).execute(pool).await?;
    sqlx::query("INSERT INTO monitoring_query_source_assignment (id,query_source_id,scope_type,scope_id) VALUES ($1,$2,'device',$3)")
        .bind(Uuid::now_v7()).bind(source).bind(host).execute(pool).await?;
    sqlx::query("INSERT INTO monitoring_metric_set (id,name,slug) VALUES ($1,$2,$2)")
        .bind(set)
        .bind(format!("boundary-set-{suffix}"))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO monitoring_metric_set_assignment (metric_set_id,scope_type,scope_id) VALUES ($1,'device',$2)")
        .bind(set).bind(host).execute(pool).await?;
    sqlx::query("INSERT INTO monitoring_metric_query (id,name,slug,query,default_show_in_list) VALUES ($1,$2,$2,'up',true)")
        .bind(metric).bind(format!("boundary-metric-{suffix}")).execute(pool).await?;
    sqlx::query("INSERT INTO monitoring_metric_set_item (metric_set_id,metric_query_id,show_in_list) VALUES ($1,$2,true)")
        .bind(set).bind(metric).execute(pool).await?;

    let series =
        |sample: Value| json!({"metric":{"piping_target_id":host.to_string()},"value":sample});
    let valid = || series(json!([Utc::now().timestamp(), "42.5"]));
    for invalid in [
        vec![],
        vec![valid(), valid()],
        vec![series(json!(["bad", "42.5"]))],
        vec![series(json!([Utc::now().timestamp(), 42.5]))],
        vec![series(json!([Utc::now().timestamp(), "NaN"]))],
        vec![series(json!([Utc::now().timestamp(), "+Inf"]))],
        vec![series(json!([Utc::now().timestamp(), "-Inf"]))],
    ] {
        *reply.lock().expect("provider reply lock") = ProviderReply::Vector(vec![valid()]);
        poll(&state).await?;
        assert_eq!(
            scalar_row(pool, host, metric)
                .await?
                .ok_or("missing valid scalar")?
                .0,
            42.5
        );
        *reply.lock().expect("provider reply lock") = ProviderReply::Vector(invalid);
        poll(&state).await?;
        assert!(
            scalar_row(pool, host, metric).await?.is_none(),
            "invalid or ambiguous response must replace previous scalar"
        );
    }
    *reply.lock().expect("provider reply lock") = ProviderReply::Vector(vec![valid()]);
    poll(&state).await?;
    let original = scalar_row(pool, host, metric)
        .await?
        .ok_or("missing valid scalar")?;
    for failure in [ProviderReply::Error, ProviderReply::Timeout] {
        *reply.lock().expect("provider reply lock") = failure;
        let before = calls.load(Ordering::SeqCst);
        tokio::time::timeout(std::time::Duration::from_secs(5), poll(&state)).await??;
        assert!(
            calls.load(Ordering::SeqCst) > before,
            "provider failure must be exercised"
        );
        assert_eq!(
            scalar_row(pool, host, metric).await?,
            Some(original),
            "failed fetch must not replace or refresh scalar"
        );
    }
    sqlx::query("UPDATE monitoring_latest_scalar SET observed_at=now()-interval '2 minutes', expires_at=now()-interval '1 minute' WHERE device_id=$1 AND metric_query_id=$2")
        .bind(host).bind(metric).execute(pool).await?;
    poll(&state).await?;
    assert!(
        scalar_row(pool, host, metric).await?.is_none(),
        "failed fetch must not revive an expired scalar"
    );
    server.abort();
    Ok(())
}

fn search(q: &str, filters: Option<&str>) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params
        .append_pair("q", q)
        .append_pair("types", "dcim.device");
    if let Some(filters) = filters {
        params.append_pair("filters", filters);
    }
    format!("/api/v1/search?{}", params.finish())
}

fn inventory(body: &Value) -> &Value {
    body["categories"]
        .as_array()
        .expect("categories")
        .iter()
        .find(|category| category["category"] == "inventory")
        .expect("inventory category")
}

async fn get_json(app: &Router, path: &str, cookie: &str) -> TestResult<(StatusCode, Value)> {
    let (status, body) = request(app, "GET", path, None, Some(cookie)).await?;
    Ok((status, serde_json::from_slice(&body)?))
}

async fn get_ok(app: &Router, path: &str, cookie: &str) -> TestResult<Value> {
    let (status, body) = get_json(app, path, cookie).await?;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    Ok(body)
}

async fn principal(pool: &sqlx::PgPool, app: &Router, with_ct: bool) -> TestResult<String> {
    let id = Uuid::now_v7();
    let name = format!("search-metrics-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(id).bind(&name).bind(format!("{name}@test.local")).execute(pool).await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(id).bind(TEST_ADMIN_USERNAME).execute(pool).await?;
    let subject = json!([format!("user:{id}")]);
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,'[]')")
        .bind(format!("{name}-inventory")).bind(&subject).execute(pool).await?;
    if with_ct {
        sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow','[\"READ\"]','[\"CONNECTION_TARGET\"]',$2,'[]')")
            .bind(format!("{name}-ct")).bind(&subject).execute(pool).await?;
    }
    common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "login failed".into())
}

fn has_field(body: &Value, field: &str) -> bool {
    body["fields"]
        .as_array()
        .is_some_and(|fields| fields.iter().any(|item| item["field"] == field))
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn poller_latest_search_respects_ct_visibility_expiry_and_generation() -> TestResult {
    let state = common::build_test_app_state().await?;
    let pool = state.db_pool.clone();
    let suffix = common::unique_suffix();
    let (host, name) = common::seed_device(&pool, &format!("search-metric-{suffix}")).await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let queries = Arc::new(Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let provider = Provider {
        calls: calls.clone(),
        queries: queries.clone(),
        host,
    };
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/api/v1/query", get(vector))
                .with_state(provider),
        )
        .await
    });
    let source = Uuid::now_v7();
    let assignment = Uuid::now_v7();
    let metric_set = Uuid::now_v7();
    let metric_a = Uuid::now_v7();
    let metric_b = Uuid::now_v7();
    sqlx::query("INSERT INTO monitoring_query_source (id,name,slug,query_url,options) VALUES ($1,$2,$2,$3,$4)")
        .bind(source).bind(format!("search-source-{suffix}")).bind(format!("http://{address}/api/v1/query")).bind(json!({"allow_private_ips":["127.0.0.1"]})).execute(&pool).await?;
    sqlx::query("INSERT INTO monitoring_query_source_assignment (id,query_source_id,scope_type,scope_id) VALUES ($1,$2,'device',$3)")
        .bind(assignment).bind(source).bind(host).execute(&pool).await?;
    sqlx::query("INSERT INTO monitoring_metric_set (id,name,slug) VALUES ($1,$2,$2)")
        .bind(metric_set)
        .bind(format!("search-set-{suffix}"))
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO monitoring_metric_set_assignment (metric_set_id,scope_type,scope_id) VALUES ($1,'device',$2)")
        .bind(metric_set).bind(host).execute(&pool).await?;
    for (id, label) in [(metric_a, "a"), (metric_b, "b")] {
        sqlx::query("INSERT INTO monitoring_metric_query (id,name,slug,query,default_show_in_list) VALUES ($1,$2,$2,'up',true)")
            .bind(id).bind(format!("search-{suffix}-{label}")).execute(&pool).await?;
        sqlx::query("INSERT INTO monitoring_metric_set_item (metric_set_id,metric_query_id,show_in_list) VALUES ($1,$2,true)")
            .bind(metric_set).bind(id).execute(&pool).await?;
    }
    let mut config = state.settings.monitoring.clone();
    config.default_set_fallback_enabled = false;
    poll_observability_list_metrics(
        &pool,
        &state.redis,
        &state.repositories.discovery,
        state.services.secret_store.as_ref(),
        &config,
    )
    .await?;
    let observed_queries = queries.lock().expect("provider query lock").clone();
    assert_eq!(
        observed_queries
            .iter()
            .filter(|query| query.as_deref() == Some("up"))
            .count(),
        1,
        "same source and metric query must be fetched once; provider queries: {observed_queries:?}"
    );
    let poller_calls = calls.load(Ordering::SeqCst);
    let app = piping_backend::app::build_router(state);
    let with_ct = principal(&pool, &app, true).await?;
    let without_ct = principal(&pool, &app, false).await?;
    let key_a = format!("metric_{metric_a}");
    let key_b = format!("metric_{metric_b}");
    let metric_text = LIFECYCLE_METRIC_VALUE.to_string();
    let integer_prefix = metric_text
        .split_once('.')
        .ok_or("fractional metric fixture")?
        .0;
    let filter = json!([{"field":key_a,"op":"eq","value":LIFECYCLE_METRIC_VALUE}]).to_string();
    let metric_search = search(&metric_text, Some(&filter));
    let result = get_ok(&app, &metric_search, &with_ct).await?;
    assert_eq!(inventory(&result)["total"], 1);
    assert_eq!(
        inventory(&result)["items"][0]["identity"]["object"]["object_id"],
        host.to_string()
    );
    let snippets = inventory(&result)["items"][0]["matches"]
        .as_array()
        .ok_or("matches")?;
    for key in [&key_a, &key_b] {
        assert!(
            snippets.iter().any(|item| item["field"] == *key
                && item["source"] == "monitoring"
                && item["value"] == LIFECYCLE_METRIC_VALUE),
            "{snippets:?}"
        );
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        poller_calls,
        "GET must not query provider"
    );
    let metadata_path = "/api/v1/inventory/list-fields?context=dcim.device";
    let metadata = get_ok(&app, metadata_path, &with_ct).await?;
    assert!(has_field(&metadata, &key_a) && has_field(&metadata, &key_b));
    let metadata = get_ok(&app, metadata_path, &without_ct).await?;
    assert!(!has_field(&metadata, &key_a) && !has_field(&metadata, &key_b));
    assert_eq!(
        get_json(&app, &metric_search, &without_ct).await?.0,
        StatusCode::BAD_REQUEST
    );
    let unprivileged = get_ok(&app, &search(&metric_text, None), &without_ct).await?;
    assert!(
        !inventory(&unprivileged)["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .any(|item| item["identity"]["object"]["object_id"] == host.to_string())
    );
    let result = get_ok(&app, &search(&name, None), &without_ct).await?;
    assert_eq!(inventory(&result)["total"], 1);
    assert_eq!(
        inventory(&result)["items"][0]["identity"]["object"]["object_id"],
        host.to_string()
    );
    assert_eq!(
        inventory(&get_ok(&app, &search(integer_prefix, Some(&filter)), &with_ct).await?)["total"],
        0
    );
    sqlx::query("UPDATE monitoring_latest_scalar SET observed_at=now()-interval '2 minutes',expires_at=now()-interval '1 minute' WHERE device_id=$1").bind(host).execute(&pool).await?;
    let metadata = get_ok(&app, metadata_path, &with_ct).await?;
    assert!(!has_field(&metadata, &key_a) && !has_field(&metadata, &key_b));
    assert_eq!(
        get_json(&app, &metric_search, &with_ct).await?.0,
        StatusCode::BAD_REQUEST
    );
    let expired = get_ok(&app, &search(&metric_text, None), &with_ct).await?;
    assert!(
        !inventory(&expired)["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .any(|item| item["identity"]["object"]["object_id"] == host.to_string())
    );
    let keys = [metric_a, metric_b].map(|metric_query_id| ScalarKey {
        device_id: Some(host),
        virtual_machine_id: None,
        metric_query_id,
    });
    let now = Utc::now();
    let values: Vec<_> = keys
        .iter()
        .map(|key| LatestScalar {
            key: key.clone(),
            query_source_id: source,
            value_type: "number",
            text_value: None,
            number_value: Some(LIFECYCLE_METRIC_VALUE),
            boolean_value: None,
            label: Some("load".into()),
            observed_at: now,
            expires_at: now + Duration::minutes(2),
        })
        .collect();
    let old_generation = generation(&pool).await?;
    assert!(write(&pool, old_generation, now, &keys, &values).await?);
    assert_eq!(
        inventory(&get_ok(&app, &metric_search, &with_ct).await?)["total"],
        1
    );
    sqlx::query("UPDATE monitoring_query_source_assignment SET enabled=false WHERE id=$1")
        .bind(assignment)
        .execute(&pool)
        .await?;
    assert!(!write(&pool, old_generation, Utc::now(), &keys, &values).await?);
    let metadata = get_ok(&app, metadata_path, &with_ct).await?;
    assert!(!has_field(&metadata, &key_a) && !has_field(&metadata, &key_b));
    assert_eq!(
        get_json(&app, &metric_search, &with_ct).await?.0,
        StatusCode::BAD_REQUEST
    );
    let revoked = get_ok(&app, &search(&metric_text, None), &with_ct).await?;
    assert!(
        !inventory(&revoked)["items"]
            .as_array()
            .ok_or("items")?
            .iter()
            .any(|item| item["identity"]["object"]["object_id"] == host.to_string())
    );
    let replacement = Uuid::now_v7();
    sqlx::query("INSERT INTO monitoring_query_source (id,name,slug,query_url) VALUES ($1,$2,$2,'https://example.test/api/v1/query')")
        .bind(replacement).bind(format!("search-replacement-{suffix}")).execute(&pool).await?;
    sqlx::query(
        "UPDATE monitoring_query_source_assignment SET query_source_id=$2,enabled=true WHERE id=$1",
    )
    .bind(assignment)
    .bind(replacement)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE monitoring_metric_query SET query='different_query' WHERE id=$1")
        .bind(metric_b)
        .execute(&pool)
        .await?;
    let replacement_generation = generation(&pool).await?;
    let replacement_values: Vec<_> = values
        .iter()
        .cloned()
        .map(|mut value| {
            value.query_source_id = replacement;
            value
        })
        .collect();
    assert!(
        write(
            &pool,
            replacement_generation,
            Utc::now(),
            &keys,
            &replacement_values
        )
        .await?
    );
    let sources: Vec<Uuid> = sqlx::query_scalar("SELECT query_source_id FROM monitoring_latest_scalar WHERE device_id=$1 ORDER BY metric_query_id").bind(host).fetch_all(&pool).await?;
    assert_eq!(sources, vec![replacement, replacement]);
    let result = get_ok(&app, &metric_search, &with_ct).await?;
    let snippets = inventory(&result)["items"][0]["matches"]
        .as_array()
        .ok_or("matches")?;
    for key in [&key_a, &key_b] {
        assert!(snippets.iter().any(|item| item["field"] == *key));
    }
    assert_eq!(calls.load(Ordering::SeqCst), poller_calls);
    server.abort();
    Ok(())
}
