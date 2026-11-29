//! Host monitoring selection batch read behaviour (PIP-672).
//!
//! The endpoint answers the server-config half of the Connections monitoring
//! cell: which requested targets the caller may see, and for each of those the
//! saved list metrics plus whether the poller's sampling window can cache them.
//! Values and freshness stay with `host-labels`, so nothing here may call a
//! provider or expose a provider endpoint.

use super::common::seed_device;
use super::*;

use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const HOST_SELECTIONS_PATH: &str = "/api/v1/monitoring/host-selections";
const PROMETHEUS_QUERY_URL: &str = "https://pip672-prom.example.test/api/v1/query";
/// One tick's worth of poller window, used only to size the fixture so the
/// case crosses the old single-window boundary.
const WINDOW_SIZED_FIXTURE: usize = 64;

/// The migrated built-in global node profile covers every seeded host and would
/// prepend four unrelated list metrics. The harness database is disposable, so
/// these tests disable only that known seed to isolate their own configuration.
async fn disable_global_node_profile(pool: &sqlx::PgPool) -> TestResult {
    let disabled = sqlx::query(
        "UPDATE monitoring_profile_assignment SET enabled=false \
         WHERE id='019ee0e0-69fb-795f-9bc3-4f26240efac1' AND scope_type='global' AND enabled",
    )
    .execute(pool)
    .await?;
    assert_eq!(disabled.rows_affected(), 1, "migrated default node assignment");
    Ok(())
}

fn body_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).to_string()
}

/// Reject any object in the payload that carries a provider endpoint or a
/// credential reference: the list row is labelled by source TYPE only.
fn assert_no_provider_secrets(value: &serde_json::Value, path: &str) {
    match value {
        serde_json::Value::Object(map) => {
            for key in map.keys() {
                assert_ne!(key, "query_url", "provider endpoint leaked at {path}");
                assert_ne!(key, "credential_ref", "credential leak at {path}");
            }
            for (key, child) in map {
                assert_no_provider_secrets(child, &format!("{path}.{key}"));
            }
        }
        serde_json::Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                assert_no_provider_secrets(child, &format!("{path}[{index}]"));
            }
        }
        _ => {}
    }
}

async fn seed_query_source(pool: &sqlx::PgPool, host_id: Uuid) -> TestResult {
    let suffix = unique_suffix();
    let source_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_query_source (name, slug, query_url, source_type) \
         VALUES ($1, $2, $3, 'prometheus') RETURNING id",
    )
    .bind(format!("pip672 prom {suffix}"))
    .bind(format!("pip672-prom-{suffix}"))
    .bind(PROMETHEUS_QUERY_URL)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_query_source_assignment (query_source_id, scope_type, scope_id) \
         VALUES ($1, 'connection_target', $2)",
    )
    .bind(source_id)
    .bind(host_id)
    .execute(pool)
    .await?;
    Ok(())
}

async fn seed_metric_set(pool: &sqlx::PgPool, host_id: Uuid) -> TestResult<Uuid> {
    let suffix = unique_suffix();
    let set_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_metric_set (name, slug) VALUES ($1, $2) RETURNING id",
    )
    .bind(format!("pip672 set {suffix}"))
    .bind(format!("pip672-set-{suffix}"))
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_metric_set_assignment (metric_set_id, scope_type, scope_id) \
         VALUES ($1, 'connection_target', $2)",
    )
    .bind(set_id)
    .bind(host_id)
    .execute(pool)
    .await?;
    Ok(set_id)
}

async fn seed_metric(
    pool: &sqlx::PgPool,
    set_id: Uuid,
    suffix: &str,
    name: &str,
    query: &str,
    source_type: &str,
    sort_order: i32,
    show_in_list: bool,
) -> TestResult<Uuid> {
    let metric_query_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_metric_query (name, slug, query, source_type, default_show_in_list) \
         VALUES ($1, $2, $3, $4, false) RETURNING id",
    )
    .bind(name)
    .bind(format!("pip672-{suffix}-{sort_order}"))
    .bind(query)
    .bind(source_type)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_metric_set_item \
         (metric_set_id, metric_query_id, show_in_list, sort_order) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(set_id)
    .bind(metric_query_id)
    .bind(show_in_list)
    .bind(sort_order)
    .execute(pool)
    .await?;
    Ok(metric_query_id)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn native_ping_is_selected_in_connections_but_not_in_detail_queries() -> TestResult {
    let harness = isolated_app::harness_with("pip716_ping", 11, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
        settings.monitoring.list_ping_max_age_seconds = Some(120);
        settings.monitoring.query_url = Some("http://127.0.0.1:9/api/v1/query".to_string());
    })
    .await?;
    let pool = harness.state.db_pool.clone();
    disable_global_node_profile(&pool).await?;
    let suffix = unique_suffix();
    let (bound, _) = seed_device(&pool, &format!("pip716-bound-{suffix}")).await?;
    let (unbound, _) = seed_device(&pool, &format!("pip716-unbound-{suffix}")).await?;
    seed_query_source(&pool, bound).await?;
    let set = seed_metric_set(&pool, unbound).await?;
    seed_metric(
        &pool,
        set,
        &suffix,
        "CPU sample",
        "test_cpu_usage",
        "prometheus",
        0,
        true,
    )
    .await?;

    let path = format!("{HOST_SELECTIONS_PATH}?target_id={bound}&target_id={unbound}");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_no_provider_secrets(&body, "$");
    for (index, id) in [bound, unbound].into_iter().enumerate() {
        let entry = &body["hosts"][index];
        assert_eq!(entry["host_id"], json!(id));
        let ping = entry["metrics"]
            .as_array()
            .expect("list metrics")
            .iter()
            .find(|metric| metric["query"] == "ping_loss_ratio[120s]")
            .expect("opted-in native ping selection");
        assert_eq!(ping["options"]["native_ping_max_age_seconds"], 120);
        assert_eq!(
            ping["options"]["native_ping_source_key"].is_string(),
            id == bound
        );

        let path = format!("/api/v1/monitoring/metrics?target_id={id}");
        let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
        assert!(!body_text(&body).contains("ping_loss_ratio"));
    }
    let path =
        format!("/api/v1/monitoring/latest?target_id={unbound}&query=ping_loss_ratio%5B120s%5D");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));

    drop(pool);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Seed `count` list descriptors in one statement so the sampling-window
/// boundary can be exercised without a 65-round-trip fixture.
async fn seed_bulk_list_metrics(
    pool: &sqlx::PgPool,
    set_id: Uuid,
    suffix: &str,
    count: i32,
) -> TestResult {
    sqlx::query(
        "WITH created AS (
             INSERT INTO monitoring_metric_query
                 (name, slug, query, source_type, default_show_in_list)
             SELECT $2 || ' metric ' || lpad(n::text, 3, '0'),
                    $2 || '-bulk-' || n,
                    'bulk_metric{' || n || '}',
                    'prometheus',
                    false
             FROM generate_series(1, $3::int) AS n
             RETURNING id, name
         )
         INSERT INTO monitoring_metric_set_item
             (metric_set_id, metric_query_id, show_in_list, sort_order)
         SELECT $1, id, true,
                (row_number() OVER (ORDER BY name))::int - 1
         FROM created",
    )
    .bind(set_id)
    .bind(suffix.to_string())
    .bind(count)
    .execute(pool)
    .await?;
    Ok(())
}

fn selection_entry<'a>(body: &'a serde_json::Value, index: usize) -> &'a serde_json::Value {
    &body["hosts"][index]
}

fn metric_names(entry: &serde_json::Value) -> Vec<String> {
    entry["metrics"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn placeholder_host_ids(body: &serde_json::Value) -> Vec<String> {
    body["hosts"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["host_id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A configured host returns its `show_in_list` descriptors in configured order,
/// carries the poller's real sampling window, and never projects a provider
/// endpoint or credential.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn host_selections_return_ordered_list_metrics_with_the_poller_window() -> TestResult {
    let harness = isolated_app::harness_with("pip672_selection", 11, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = harness.state.db_pool.clone();
    disable_global_node_profile(&pool).await?;
    let prefix = format!("pip672-sel-{}", unique_suffix());
    let (host_id, _) = seed_device(&pool, &prefix).await?;

    seed_query_source(&pool, host_id).await?;
    let set_id = seed_metric_set(&pool, host_id).await?;
    seed_bulk_list_metrics(&pool, set_id, &prefix, i32::try_from(WINDOW_SIZED_FIXTURE)?).await?;

    // Two descriptors with identical query and label text but different stored
    // ids and different source families. The read model deduplicates by id, so
    // both must survive, and only the resolvable family may be named.
    let duplicate_query = "shared_metric{job=\"pip672\"}";
    let prometheus_dup = seed_metric(
        &pool,
        set_id,
        &prefix,
        "pip672 shared prometheus",
        duplicate_query,
        "prometheus",
        i32::try_from(WINDOW_SIZED_FIXTURE)?,
        true,
    )
    .await?;
    let zabbix_dup = seed_metric(
        &pool,
        set_id,
        &prefix,
        "pip672 shared zabbix",
        duplicate_query,
        "zabbix",
        i32::try_from(WINDOW_SIZED_FIXTURE)? + 1,
        true,
    )
    .await?;
    // A saved descriptor that is not a list metric must not be projected.
    seed_metric(
        &pool,
        set_id,
        &prefix,
        "pip672 inspector only",
        "inspector_metric{}",
        "prometheus",
        i32::try_from(WINDOW_SIZED_FIXTURE)? + 2,
        false,
    )
    .await?;

    // Request order and duplicates are the caller's contract.
    let path = format!("{HOST_SELECTIONS_PATH}?target_id={host_id}&target_id={host_id}");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_no_provider_secrets(&body, "$");

    let hosts = body["hosts"].as_array().ok_or("hosts array")?;
    assert_eq!(hosts.len(), 2, "duplicates are echoed, not collapsed");
    for entry in hosts {
        assert_eq!(entry["host_id"], json!(host_id.to_string()));
        assert_eq!(entry["configured"], json!(true));
    }
    let entry = selection_entry(&body, 0);
    let metrics = entry["metrics"].as_array().ok_or("metrics array")?;
    assert_eq!(
        metrics.len(),
        WINDOW_SIZED_FIXTURE + 2,
        "every selected descriptor is returned, not just one poller window"
    );

    let names = metric_names(entry);
    assert_eq!(names[0], format!("{prefix} metric 001"));
    assert_eq!(names[WINDOW_SIZED_FIXTURE - 1], format!("{prefix} metric 064"));
    assert!(
        !names.iter().any(|name| name == "pip672 inspector only"),
        "a descriptor without show_in_list must not be projected"
    );
    assert!(
        metrics
            .iter()
            .all(|metric| metric.get("within_sampling_window").is_none()
                && metric.get("descriptor").is_none()),
        "the read model returns descriptors directly: no per-tick sampling flag"
    );

    // Identical query text is not an identity: both stored descriptors survive.
    let shared = &metrics[WINDOW_SIZED_FIXTURE..];
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0]["query"], shared[1]["query"]);
    assert_eq!(
        shared[0]["metric_query_id"],
        json!(prometheus_dup.to_string())
    );
    assert_eq!(
        shared[1]["metric_query_id"],
        json!(zabbix_dup.to_string())
    );

    // Only source types are projected, and only those the resolver resolves.
    assert_eq!(entry["resolved_source_types"], json!(["prometheus"]));

    // The hard batch bound rejects an oversized request before any read.
    let oversized = (0..=50)
        .map(|_| format!("target_id={host_id}"))
        .collect::<Vec<_>>()
        .join("&");
    let (status, body) = request(
        &harness.app,
        "GET",
        &format!("{HOST_SELECTIONS_PATH}?{oversized}"),
        None,
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// An unknown id and a visible-but-unconfigured id answer the same placeholder:
/// no error, no count, no name, and no way to tell the two apart.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn host_selections_hide_unknown_and_unconfigured_targets_identically() -> TestResult {
    let harness = isolated_app::harness_with("pip672_hidden", 12, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = harness.state.db_pool.clone();
    disable_global_node_profile(&pool).await?;
    let prefix = format!("pip672-hidden-{}", unique_suffix());
    let (unconfigured_id, unknown_name) = seed_device(&pool, &prefix).await?;
    let unknown_id = Uuid::now_v7();

    let path = format!(
        "{HOST_SELECTIONS_PATH}?target_id={unconfigured_id}&target_id={unknown_id}"
    );
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_no_provider_secrets(&body, "$");
    assert_eq!(
        placeholder_host_ids(&body),
        vec![unconfigured_id.to_string(), unknown_id.to_string()],
        "request order is preserved"
    );

    for entry in body["hosts"].as_array().ok_or("hosts array")? {
        assert_eq!(entry["configured"], json!(false));
        assert_eq!(entry["metrics"], json!([]));
        assert_eq!(entry["resolved_source_types"], json!([]));
    }
    let mut first = selection_entry(&body, 0).clone();
    let mut second = selection_entry(&body, 1).clone();
    // The requested id is echoed by contract; every other field must match.
    first["host_id"] = json!(null);
    second["host_id"] = json!(null);
    assert_eq!(
        first, second,
        "a hidden id and a real unconfigured id must be indistinguishable"
    );
    assert!(
        !body_text(&serde_json::to_vec(&body)?).contains(&unknown_name),
        "the response must never disclose a host name"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The batch is host-only by construction: a stored `ip_address` row that shares
/// a visible device's UUID and carries a scrape assignment must not be read, so
/// the device answers with its own (empty) configuration.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn host_selections_never_describe_a_typed_target_sharing_the_uuid() -> TestResult {
    let harness = isolated_app::harness_with("pip672_kind", 13, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = harness.state.db_pool.clone();
    disable_global_node_profile(&pool).await?;
    let prefix = format!("pip672-kind-{}", unique_suffix());
    let (device_id, _) = seed_device(&pool, &prefix).await?;
    let suffix = unique_suffix();
    let profile_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_profile (name, slug, enabled) VALUES ($1, $2, true) RETURNING id",
    )
    .bind(format!("pip672 profile {suffix}"))
    .bind(format!("pip672-profile-{suffix}"))
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO monitoring_profile_assignment (profile_id, scope_type, scope_id) \
         VALUES ($1, 'ip_address', $2)",
    )
    .bind(profile_id)
    .bind(device_id)
    .execute(&pool)
    .await?;
    let mut connection = pool.acquire().await?;
    // The inventory capture trigger requires explicit native provenance on the
    // connection, exactly like every other non-transactional fixture insert.
    sqlx::query("SELECT set_config('piping.inventory_origin', 'native', false)")
        .execute(&mut *connection)
        .await?;
    sqlx::query(
        "INSERT INTO ipam_ipaddress \
         (id, custom_field_data, address, status, dns_name, description, comments) \
         VALUES ($1, '{}'::jsonb, '192.0.2.7/32'::inet, 'active', $2, '', '')",
    )
    .bind(device_id)
    .bind(format!("pip672-address-{suffix}"))
    .execute(&mut *connection)
    .await?;
    drop(connection);

    let path = format!("{HOST_SELECTIONS_PATH}?target_id={device_id}");
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(body["hosts"].as_array().map(Vec::len), Some(1));
    let entry = selection_entry(&body, 0);
    assert_eq!(entry["host_id"], json!(device_id.to_string()));
    assert_eq!(
        entry["configured"],
        json!(false),
        "the address row's scrape assignment must not describe the device"
    );
    assert_eq!(entry["metrics"], json!([]));
    assert_eq!(entry["resolved_source_types"], json!([]));

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A restricted caller must not receive a hidden host's configuration: the same
/// composed row predicate decides the batch that resolves the configuration.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn host_selections_follow_row_visibility_for_restricted_callers() -> TestResult {
    let harness = isolated_app::harness_with("pip672_policy", 14, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = harness.state.db_pool.clone();
    disable_global_node_profile(&pool).await?;
    let prefix = format!("pip672-policy-{}", unique_suffix());
    let (visible_id, _) = seed_device(&pool, &prefix).await?;
    let (hidden_id, _) = seed_device(&pool, &prefix).await?;

    for (host_id, name) in [
        (visible_id, format!("{prefix} visible metric")),
        (hidden_id, format!("{prefix} hidden metric")),
    ] {
        let set_id = seed_metric_set(&pool, host_id).await?;
        seed_metric(
            &pool,
            set_id,
            &format!("{prefix}-{}", unique_suffix()),
            &name,
            "up{}",
            "prometheus",
            0,
            true,
        )
        .await?;
    }

    let path = format!("{HOST_SELECTIONS_PATH}?target_id={visible_id}&target_id={hidden_id}");
    // Fixture proof: an unrestricted caller sees both configurations.
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let admin_body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(admin_body["hosts"][0]["configured"], json!(true));
    assert_eq!(admin_body["hosts"][1]["configured"], json!(true));

    let principal = restricted_connection_target_principal(&harness, visible_id).await?;
    let (status, body) = request(
        &harness.app,
        "GET",
        &path,
        None,
        Some(&principal.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_no_provider_secrets(&body, "$");

    let visible = selection_entry(&body, 0);
    assert_eq!(visible["host_id"], json!(visible_id.to_string()));
    assert_eq!(visible["configured"], json!(true));
    assert_eq!(
        metric_names(visible),
        vec![format!("{prefix} visible metric")]
    );

    let hidden = selection_entry(&body, 1);
    assert_eq!(hidden["host_id"], json!(hidden_id.to_string()));
    assert_eq!(
        hidden,
        &json!({
            "host_id": hidden_id.to_string(),
            "configured": false,
            "metrics": [],
            "resolved_source_types": [],
        }),
        "a hidden configured host must answer the unconfigured placeholder"
    );

    // Revoke the target grant durably and advance the real policy generation:
    // the SAME cookie must now see the SAME host as the unconfigured
    // placeholder, without a 403 and without leaking the old configuration.
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(principal.target_policy_id)
        .execute(&harness.state.db_pool)
        .await?;
    advance_policy_generation(&harness).await?;

    let (status, body) = request(
        &harness.app,
        "GET",
        &path,
        None,
        Some(&principal.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let revoked_body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_no_provider_secrets(&revoked_body, "$");
    let revoked = selection_entry(&revoked_body, 0);
    assert_eq!(revoked["host_id"], json!(visible_id.to_string()));
    assert_eq!(
        revoked,
        &json!({
            "host_id": visible_id.to_string(),
            "configured": false,
            "metrics": [],
            "resolved_source_types": [],
        }),
        "a revoked target must be indistinguishable from a hidden one"
    );
    assert!(
        !body_text(&serde_json::to_vec(&revoked_body)?).contains("visible metric"),
        "the revoked answer must not carry the old metric name"
    );
    assert!(
        !body_text(&serde_json::to_vec(&revoked_body)?).contains(&prefix),
        "the revoked answer must not carry any configured descriptor"
    );

    // Control: the route still serves a permitted caller the full configuration,
    // so the placeholder above is the policy decision, not a broken read.
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let admin_body: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(admin_body["hosts"][0]["configured"], json!(true));
    assert_eq!(
        metric_names(selection_entry(&admin_body, 0)),
        vec![format!("{prefix} visible metric")]
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Advance the shared policy-cache generation through the harness's own Redis
/// connection, so the next evaluation observes a policy write.
async fn advance_policy_generation(harness: &isolated_app::Harness) -> TestResult {
    let mut redis = harness.state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

struct RestrictedPrincipal {
    cookie: String,
    target_policy_id: Uuid,
}

/// A subject whose only grants are `Read × Monitoring` plus
/// `Read × ConnectionTarget` on one host — the same policy shape the monitoring
/// preview and coverage suites use for the row-visibility case.
async fn restricted_connection_target_principal(
    harness: &isolated_app::Harness,
    visible_host: Uuid,
) -> TestResult<RestrictedPrincipal> {
    let pool = harness.state.db_pool.clone();
    let user_id = Uuid::now_v7();
    let name = format!("pip672-scope-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user_id)
    .bind(name.clone())
    .bind(format!("{name}@test.local"))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user_id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(&pool)
    .await?;
    let subjects = json!([format!("user:{user_id}")]);
    sqlx::query(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) \
         VALUES ($1, 'allow', '[\"READ\"]', $2, $3, '[]'::jsonb)",
    )
    .bind(format!("{name}-monitoring"))
    .bind(json!(["MONITORING"]))
    .bind(subjects.clone())
    .execute(&pool)
    .await?;
    let target_policy_id: Uuid = sqlx::query_scalar(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) \
         VALUES ($1, 'allow', '[\"READ\"]', $2, $3, $4) RETURNING id",
    )
    .bind(format!("{name}-targets"))
    .bind(json!(["CONNECTION_TARGET"]))
    .bind(subjects)
    .bind(json!([visible_host.to_string()]))
    .fetch_one(&pool)
    .await?;

    advance_policy_generation(harness).await?;

    let cookie = login_and_get_cookie(&harness.app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("restricted principal login failed")?;
    Ok(RestrictedPrincipal {
        cookie,
        target_policy_id,
    })
}
