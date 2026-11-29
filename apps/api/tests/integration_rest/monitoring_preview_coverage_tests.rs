//! PIP-423: honest human service-discovery pagination and coverage state
//! filtering.
//!
//! Every case runs against a freshly migrated `crate::isolated_app` database and
//! never reads monitoring rows from a shared parent database: PIP-422 showed the
//! parent state is not a reliable fixture. The global profile assignment seeded
//! by migration `0020` is removed per case, so a host only becomes scrape-eligible
//! through the assignment the test creates.

use super::common::seed_device;
use super::*;

use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PREVIEW: &str = "/api/v1/monitoring/sd/preview";
const COVERAGE: &str = "/api/v1/monitoring/coverage";
const MACHINE_SD: &str = "/api/v1/monitoring/sd";
const SD_TOKEN: &str = "itest-pip423-sd-token";

fn unique_prefix(kind: &str) -> String {
    format!("itest-pip423-{kind}-{}", unique_suffix())
}

fn app_with(
    harness: &crate::isolated_app::Harness,
    configure: impl FnOnce(&mut piping_inventory_domain::config::Settings),
) -> (piping_backend::app::AppState, axum::Router) {
    let mut state = harness.state.clone();
    configure(Arc::make_mut(&mut state.settings));
    let app = piping_backend::app::build_router(state.clone());
    (state, app)
}

async fn admin_session(
    harness: &crate::isolated_app::Harness,
    configure: impl FnOnce(&mut piping_inventory_domain::config::Settings),
) -> TestResult<(piping_backend::app::AppState, axum::Router, String)> {
    let (state, app) = app_with(harness, configure);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login failed")?;
    Ok((state, app, cookie))
}

async fn rename_device(pool: &sqlx::PgPool, host_id: Uuid, name: &str) -> TestResult {
    sqlx::query("UPDATE dcim_device SET name = $2 WHERE id = $1")
        .bind(host_id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop the migration-seeded global assignment so a host has no scrape unless
/// this test creates one; the global row would otherwise match every host.
async fn clear_global_assignments(pool: &sqlx::PgPool) -> TestResult {
    sqlx::query("DELETE FROM monitoring_profile_assignment WHERE scope_type = 'global'")
        .execute(pool)
        .await?;
    Ok(())
}

async fn seed_node_profile(pool: &sqlx::PgPool, slug: &str) -> TestResult<Uuid> {
    let profile_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_profile (name, slug, enabled) VALUES ('PIP-423 fixture', $1, true) RETURNING id",
    )
    .bind(slug)
    .fetch_one(pool)
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO monitoring_profile_item (profile_id, exporter_id, enabled, sort_order, labels) SELECT $1, id, true, 0, '{}'::jsonb FROM monitoring_exporter WHERE slug = 'node'",
    )
    .bind(profile_id)
    .execute(pool)
    .await?
    .rows_affected();
    assert_eq!(inserted, 1, "fixture requires the migrated node exporter");
    Ok(profile_id)
}

async fn seed_assignment(
    pool: &sqlx::PgPool,
    profile_id: Uuid,
    host_id: Uuid,
    enabled: bool,
    target: Option<&str>,
) -> TestResult<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO monitoring_profile_assignment (profile_id, scope_type, scope_id, weight, enabled, target) VALUES ($1, 'connection_target', $2, 0, $3, $4) RETURNING id",
    )
    .bind(profile_id)
    .bind(host_id)
    .bind(enabled)
    .bind(target)
    .fetch_one(pool)
    .await?)
}

/// A subject whose only grants are `Read × Monitoring` plus `Read ×
/// ConnectionTarget` on one host — the row-visibility case the preview and the
/// coverage view must both honour.
async fn restricted_principal(
    pool: &sqlx::PgPool,
    app: &axum::Router,
    visible_host: Uuid,
) -> TestResult<String> {
    let user_id = Uuid::now_v7();
    let name = format!("pip423-scope-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user_id)
    .bind(name.clone())
    .bind(format!("{name}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) SELECT $1, c.password_hash, now() FROM auth_user_credential c JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user_id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let subjects = json!([format!("user:{user_id}")]);
    sqlx::query(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1, 'allow', '[\"READ\"]', $2, $3, '[]'::jsonb)",
    )
    .bind(format!("{name}-monitoring"))
    .bind(json!(["MONITORING"]))
    .bind(subjects.clone())
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1, 'allow', '[\"READ\"]', $2, $3, $4)",
    )
    .bind(format!("{name}-targets"))
    .bind(json!(["CONNECTION_TARGET"]))
    .bind(subjects)
    .bind(json!([visible_host.to_string()]))
    .execute(pool)
    .await?;
    login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "restricted principal login failed".into())
}

/// A no-scrape first SQL row must not consume the first eligible page slot.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn preview_pages_after_eligibility_with_exact_total() -> TestResult {
    let harness = crate::isolated_app::harness("pip423_page", 5).await?;
    let (state, app, cookie) = admin_session(&harness, |settings| {
        settings.monitoring.sd_max_limit = 1;
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = &state.db_pool;
    let prefix = unique_prefix("page");
    let (no_scrape_id, _) = seed_device(pool, &prefix).await?;
    let (eligible_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, no_scrape_id, &format!("{prefix}-a-no-scrape")).await?;
    rename_device(pool, eligible_id, &format!("{prefix}-b-eligible")).await?;
    clear_global_assignments(pool).await?;
    let profile_id = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    seed_assignment(pool, profile_id, eligible_id, true, Some("b.example")).await?;

    let path = format!("{PREVIEW}?search={prefix}&limit=1&offset=0");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["matched_hosts"], json!(2));
    assert_eq!(body["limit"], json!(1));
    assert_eq!(body["offset"], json!(0));
    assert_eq!(body["scan_limit"], json!(10));
    assert_eq!(body["complete"], json!(true));
    assert_eq!(body["groups_count"], json!(1));
    assert_eq!(body["targets_count"], json!(1));
    assert_eq!(body["reason_totals"]["no_assignment"], json!(1));
    assert_eq!(body["reason_totals"]["disabled_assignment"], json!(0));
    let hosts = body["hosts"].as_array().ok_or("preview hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(eligible_id.to_string()));

    // Offset is applied after eligibility: the only eligible host is gone.
    let path = format!("{PREVIEW}?search={prefix}&limit=1&offset=1");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["offset"], json!(1));
    assert_eq!(body["complete"], json!(false));
    assert!(body["hosts"].as_array().ok_or("preview hosts")?.is_empty());

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// `reason_totals` keeps the canonical reasons of excluded candidates, and row
/// visibility narrows totals, reasons and the assignment projection together.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn preview_reasons_and_assignment_projection_follow_row_visibility() -> TestResult {
    let harness = crate::isolated_app::harness("pip423_reasons", 6).await?;
    let (state, app, cookie) = admin_session(&harness, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = &state.db_pool;
    let prefix = unique_prefix("reasons");
    let (disabled_id, _) = seed_device(pool, &prefix).await?;
    let (no_target_id, _) = seed_device(pool, &prefix).await?;
    let (covered_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, disabled_id, &format!("{prefix}-a-disabled")).await?;
    rename_device(pool, no_target_id, &format!("{prefix}-b-no-target")).await?;
    rename_device(pool, covered_id, &format!("{prefix}-c-covered")).await?;
    clear_global_assignments(pool).await?;
    // An address-less target source makes the enabled-but-targetless host render
    // no target, i.e. its canonical `no_target` reason.
    sqlx::query("UPDATE monitoring_exporter SET default_target_source = 'interface_addresses' WHERE slug = 'node'")
        .execute(pool)
        .await?;
    let profile_id = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    let disabled_assignment =
        seed_assignment(pool, profile_id, disabled_id, false, Some("a.example")).await?;
    let no_target_assignment = seed_assignment(pool, profile_id, no_target_id, true, None).await?;
    let covered_assignment =
        seed_assignment(pool, profile_id, covered_id, true, Some("c.example")).await?;

    let path = format!("{PREVIEW}?search={prefix}");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    // The disabled host has no scrape and no metrics; the targetless host keeps a
    // resolved scrape, so it stays eligible for the preview page.
    assert_eq!(body["total"], json!(2));
    assert_eq!(body["matched_hosts"], json!(3));
    assert_eq!(body["reason_totals"]["disabled_assignment"], json!(1));
    assert_eq!(body["reason_totals"]["no_target"], json!(1));
    assert_eq!(body["reason_totals"]["no_assignment"], json!(0));
    let admin_preview_hosts = body["hosts"].as_array().ok_or("preview hosts")?;
    assert_eq!(admin_preview_hosts.len(), 2);
    assert!(
        admin_preview_hosts
            .iter()
            .all(|host| host["host_id"] != json!(disabled_id.to_string()))
    );

    // Later pages are stable: the same offset returns the same eligible host.
    let first_page = format!("{PREVIEW}?search={prefix}&limit=1&offset=0");
    let (status, body) = request(&app, "GET", &first_page, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(2));
    assert_eq!(body["complete"], json!(false));
    let hosts = body["hosts"].as_array().ok_or("preview hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(no_target_id.to_string()));

    let later_page = format!("{PREVIEW}?search={prefix}&limit=1&offset=1");
    let mut previous_later_page = None;
    for _ in 0..2 {
        let (status, body) = request(&app, "GET", &later_page, None, Some(&cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let body: Value = serde_json::from_slice(&body)?;
        assert_eq!(body["total"], json!(2));
        assert_eq!(body["offset"], json!(1));
        assert_eq!(body["complete"], json!(false));
        let hosts = body["hosts"].as_array().ok_or("preview hosts")?;
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0]["host_id"], json!(covered_id.to_string()));
        if let Some(previous) = previous_later_page.as_ref() {
            assert_eq!(&body, previous);
        }
        previous_later_page = Some(body);
    }

    let restricted = restricted_principal(pool, &app, disabled_id).await?;
    let (status, body) = request(&app, "GET", &path, None, Some(&restricted)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(0));
    assert_eq!(body["matched_hosts"], json!(1));
    assert_eq!(body["complete"], json!(true));
    assert_eq!(body["reason_totals"]["disabled_assignment"], json!(1));
    assert_eq!(body["reason_totals"]["no_target"], json!(0));
    assert!(body["hosts"].as_array().ok_or("preview hosts")?.is_empty());

    let coverage_path = format!("{COVERAGE}?search={prefix}");
    let (status, body) = request(&app, "GET", &coverage_path, None, Some(&restricted)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["totals"]["hosts_total"], json!(1));
    let hosts = body["hosts"].as_array().ok_or("coverage hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(disabled_id.to_string()));
    assert_eq!(hosts[0]["reason"], json!("disabled_assignment"));
    let visible_assignments = body["assignments"].as_array().ok_or("assignments")?;
    assert!(
        visible_assignments
            .iter()
            .any(|item| item["assignment_id"] == json!(disabled_assignment.to_string()))
    );
    for hidden in [no_target_assignment, covered_assignment] {
        assert!(
            !visible_assignments
                .iter()
                .any(|item| item["assignment_id"] == json!(hidden.to_string()))
        );
    }

    // The same projection is complete for a caller who sees the whole fleet.
    let (status, body) = request(&app, "GET", &coverage_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(3));
    assert_eq!(body["totals"]["hosts_total"], json!(3));
    let all_assignments = body["assignments"].as_array().ok_or("assignments")?;
    for assignment in [
        disabled_assignment,
        no_target_assignment,
        covered_assignment,
    ] {
        assert!(
            all_assignments
                .iter()
                .any(|item| item["assignment_id"] == json!(assignment.to_string()))
        );
    }

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The coverage `state` filter selects the page before pagination and leaves the
/// fleet totals and assignment projection untouched.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn coverage_state_filter_paginates_before_fleet_totals() -> TestResult {
    let harness = crate::isolated_app::harness("pip423_coverage", 7).await?;
    let (state, app, cookie) = admin_session(&harness, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = &state.db_pool;
    let prefix = unique_prefix("coverage");
    let (no_assignment_id, _) = seed_device(pool, &prefix).await?;
    let (disabled_id, _) = seed_device(pool, &prefix).await?;
    let (covered_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, no_assignment_id, &format!("{prefix}-a-no-scrape")).await?;
    rename_device(pool, disabled_id, &format!("{prefix}-b-disabled")).await?;
    rename_device(pool, covered_id, &format!("{prefix}-c-covered")).await?;
    clear_global_assignments(pool).await?;
    let profile_id = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    seed_assignment(pool, profile_id, disabled_id, false, Some("b.example")).await?;
    seed_assignment(pool, profile_id, covered_id, true, Some("c.example")).await?;

    let path = format!("{COVERAGE}?search={prefix}&state=no_scrape&limit=1&offset=0");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(2));
    assert_eq!(body["limit"], json!(1));
    assert_eq!(body["offset"], json!(0));
    assert_eq!(body["totals"]["hosts_total"], json!(3));
    assert_eq!(body["totals"]["no_scrape"], json!(2));
    assert_eq!(body["totals"]["covered"], json!(1));
    let hosts = body["hosts"].as_array().ok_or("coverage hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(no_assignment_id.to_string()));
    assert_eq!(hosts[0]["state"], json!("no_scrape"));
    let fleet_assignments = body["assignments"].as_array().ok_or("assignments")?.len();

    let path = format!("{COVERAGE}?search={prefix}&state=no_scrape&limit=1&offset=1");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(2));
    let hosts = body["hosts"].as_array().ok_or("coverage hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(disabled_id.to_string()));

    let path = format!("{COVERAGE}?search={prefix}&state=covered");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["totals"]["hosts_total"], json!(3));
    assert_eq!(
        body["assignments"].as_array().ok_or("assignments")?.len(),
        fleet_assignments
    );
    let hosts = body["hosts"].as_array().ok_or("coverage hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(covered_id.to_string()));

    let path = format!("{COVERAGE}?search={prefix}&state=covered&limit=1&offset=1");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(1));
    assert!(body["hosts"].as_array().ok_or("coverage hosts")?.is_empty());

    let path = format!("{COVERAGE}?search={prefix}&state=bogus");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["code"], json!("VALIDATION_ERROR"));
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("`state`"))
    );

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A fleet that cannot be resolved inside the bounded scan or target budget is
/// refused as a whole instead of returning a partial page.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn preview_budget_overflow_refuses_the_whole_request() -> TestResult {
    let harness = crate::isolated_app::harness("pip423_budget", 8).await?;
    let (state, app, cookie) = admin_session(&harness, |settings| {
        settings.monitoring.sd_max_limit = 1;
        settings.monitoring.default_set_fallback_enabled = false;
    })
    .await?;
    let pool = &state.db_pool;
    let prefix = unique_prefix("budget");
    clear_global_assignments(pool).await?;
    let profile_id = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    for (index, target) in ["first.example", "second.example"].into_iter().enumerate() {
        let (host_id, _) = seed_device(pool, &prefix).await?;
        rename_device(pool, host_id, &format!("{prefix}-target-{index}-{target}")).await?;
        seed_assignment(pool, profile_id, host_id, true, Some(target)).await?;
    }

    let path = format!("{PREVIEW}?search={prefix}");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["code"], json!("VALIDATION_ERROR"));
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("target budget exceeded"))
    );

    // Nine more hosts push the candidate count past `min(10 * sd_max_limit, …)`.
    for index in 0..9 {
        let (host_id, _) = seed_device(pool, &prefix).await?;
        rename_device(pool, host_id, &format!("{prefix}-scan-{index}")).await?;
        seed_assignment(pool, profile_id, host_id, true, Some("scan.example")).await?;
    }
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&body)
    );
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["code"], json!("VALIDATION_ERROR"));
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("scan budget exceeded"))
    );

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Preview pagination is a human-view concern; the machine feed and its token
/// authentication keep their contract.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn preview_pagination_leaves_machine_feed_unchanged() -> TestResult {
    let harness = crate::isolated_app::harness("pip423_machine", 9).await?;
    let (state, app, cookie) = admin_session(&harness, |settings| {
        settings.monitoring.default_set_fallback_enabled = false;
        settings.monitoring.sd_token = Some(String::from(SD_TOKEN));
    })
    .await?;
    let pool = &state.db_pool;
    let prefix = unique_prefix("machine");
    let (host_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, host_id, &format!("{prefix}-host")).await?;
    clear_global_assignments(pool).await?;
    let profile_id = seed_node_profile(pool, &format!("{prefix}-profile")).await?;
    seed_assignment(pool, profile_id, host_id, true, Some("machine.example")).await?;

    let machine_path = format!("{MACHINE_SD}?search={prefix}");
    let (status, _) = request(&app, "GET", &machine_path, None, None).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, first_feed) =
        request_with_auth(&app, "GET", &machine_path, None, None, Some(SD_TOKEN)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&first_feed)
    );
    let groups: Value = serde_json::from_slice(&first_feed)?;
    let groups = groups.as_array().ok_or("machine feed groups")?;
    assert_eq!(
        groups
            .iter()
            .map(|group| group["targets"].as_array().map_or(0, Vec::len))
            .sum::<usize>(),
        1
    );

    let preview_path = format!("{PREVIEW}?search={prefix}&limit=1&offset=0");
    let (status, body) = request(&app, "GET", &preview_path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: Value = serde_json::from_slice(&body)?;
    assert_eq!(body["total"], json!(1));
    assert_eq!(body["complete"], json!(true));

    let (status, second_feed) =
        request_with_auth(&app, "GET", &machine_path, None, None, Some(SD_TOKEN)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&second_feed)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&first_feed)?,
        serde_json::from_slice::<Value>(&second_feed)?,
        "the machine feed must not change because a human preview was paged"
    );

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}
