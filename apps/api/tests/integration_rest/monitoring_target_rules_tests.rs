//! PIP-250: monitoring target-rule REST contract.
//!
//! Every case runs against a freshly migrated `crate::isolated_app` database, so
//! the matched-host counts are exactly the hosts the case seeds; nothing here
//! reads monitoring or inventory rows from a shared parent database.
//!
//! Covered behaviour:
//!   * CRUD with canonical match, ordered profile ids and replacement;
//!   * validation errors, including the strict 249 match vocabulary;
//!   * the actor-relative zero-match guard: 400 without `allow_empty`, no
//!     partial write, and the explicit opt-in;
//!   * exact matched/eligible/target preview counts, the matched-host sample
//!     (status-filtered and no-target hosts included), per-field explain and
//!     paging;
//!   * row visibility: an invisible `host_id` is the same 404 as an absent one
//!     and the counts do not disclose hidden hosts;
//!   * permissions: a denied caller cannot read or mutate, and a write-only
//!     caller gets no implicit target read grant;
//!   * scan and target budget overflow refuse the whole request;
//!   * the draft preview's targets match the saved rule's service-discovery
//!     render for the same visible host.

use super::common::seed_device;
use super::*;

use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RULES: &str = "/api/v1/monitoring/target-rules";
const PREVIEW: &str = "/api/v1/monitoring/target-rules/preview";
const SD_PREVIEW: &str = "/api/v1/monitoring/sd/preview";

const TAG_A: &str = "018f0f2a-0000-7000-8000-0000000000aa";

fn unique_prefix(kind: &str) -> String {
    format!("itest-pip250-{kind}-{}", unique_suffix())
}

fn body_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).to_string()
}

async fn rename_device(pool: &sqlx::PgPool, host_id: Uuid, name: &str) -> TestResult {
    sqlx::query("UPDATE dcim_device SET name = $2 WHERE id = $1")
        .bind(host_id)
        .bind(name)
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_device_status(pool: &sqlx::PgPool, host_id: Uuid, status: &str) -> TestResult {
    sqlx::query("UPDATE dcim_device SET status = $2 WHERE id = $1")
        .bind(host_id)
        .bind(status)
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_device_tags(pool: &sqlx::PgPool, host_id: Uuid, tags: &[&str]) -> TestResult {
    let tags = tags.iter().map(|tag| tag.to_string()).collect::<Vec<_>>();
    sqlx::query("UPDATE dcim_device SET tags = $2 WHERE id = $1")
        .bind(host_id)
        .bind(&tags)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop the migration-seeded global assignment so the saved-rule service
/// discovery render contains only the target rule this case creates.
async fn clear_global_assignments(pool: &sqlx::PgPool) -> TestResult {
    sqlx::query("DELETE FROM monitoring_profile_assignment WHERE scope_type = 'global'")
        .execute(pool)
        .await?;
    Ok(())
}

async fn seed_profile(pool: &sqlx::PgPool, slug: &str, items: &[(&str, bool)]) -> TestResult<Uuid> {
    let profile_id: Uuid = sqlx::query_scalar(
        "INSERT INTO monitoring_profile (name, slug, enabled) VALUES ('PIP-250 fixture', $1, true) RETURNING id",
    )
    .bind(slug)
    .fetch_one(pool)
    .await?;
    for (index, (exporter_slug, enabled)) in items.iter().enumerate() {
        let inserted = sqlx::query(
            "INSERT INTO monitoring_profile_item (profile_id, exporter_id, enabled, sort_order, labels) SELECT $1, id, $3, $4, '{}'::jsonb FROM monitoring_exporter WHERE slug = $2",
        )
        .bind(profile_id)
        .bind(*exporter_slug)
        .bind(*enabled)
        .bind(i32::try_from(index)?)
        .execute(pool)
        .await?
        .rows_affected();
        assert_eq!(inserted, 1, "fixture requires the {exporter_slug} exporter");
    }
    Ok(profile_id)
}

async fn seed_local_user(pool: &sqlx::PgPool) -> TestResult<(Uuid, String)> {
    let user_id = Uuid::now_v7();
    let name = format!("pip250-user-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user_id)
    .bind(&name)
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
    Ok((user_id, name))
}

async fn grant_policy(
    pool: &sqlx::PgPool,
    subject: Uuid,
    actions: &[&str],
    resource_types: &[&str],
    resources: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1, 'allow', $2, $3, $4, $5)",
    )
    .bind(format!("pip250-policy-{}", unique_suffix()))
    .bind(json!(actions))
    .bind(json!(resource_types))
    .bind(json!([format!("user:{subject}")]))
    .bind(resources)
    .execute(pool)
    .await?;
    Ok(())
}

async fn login(app: &axum::Router, username: &str) -> TestResult<String> {
    login_and_get_cookie(app, username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| format!("login failed for {username}").into())
}

async fn rule_count(pool: &sqlx::PgPool) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM monitoring_target_rule")
            .fetch_one(pool)
            .await?,
    )
}

fn app_with_settings(
    harness: &crate::isolated_app::Harness,
    configure: impl FnOnce(&mut piping_inventory_domain::config::Settings),
) -> (piping_backend::app::AppState, axum::Router) {
    let mut state = harness.state.clone();
    configure(Arc::make_mut(&mut state.settings));
    let app = piping_backend::app::build_router(state.clone());
    (state, app)
}

/// Create, read, replace and delete a rule, with the canonical document and the
/// ordered profile set; every invalid draft is a 400 validation error.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn target_rule_crud_canonical_document_and_validation() -> TestResult {
    let harness = crate::isolated_app::harness("pip250_crud", 2).await?;
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let pool = &harness.state.db_pool;
    let prefix = unique_prefix("crud");
    let (host_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, host_id, &format!("{prefix}-a")).await?;
    let profile_a = seed_profile(pool, &format!("{prefix}-profile-a"), &[("node", true)]).await?;
    let profile_b =
        seed_profile(pool, &format!("{prefix}-profile-b"), &[("process", true)]).await?;

    let create = json!({
        "match": {"kind": ["device"]},
        "enabled": true,
        "profile_ids": [profile_b, profile_a],
    });
    let (status, body) = request(
        &app,
        "POST",
        RULES,
        Some(&create.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let created: Value = serde_json::from_slice(&body)?;
    let rule_id = created["id"].as_str().ok_or("created rule id")?.to_string();
    assert_eq!(created["canonical_match"], json!({"kind": ["device"]}));
    assert_eq!(created["enabled"], json!(true));
    assert_eq!(
        created["profile_ids"],
        json!([profile_b.to_string(), profile_a.to_string()])
    );

    let (status, body) = request(&app, "GET", RULES, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let listed: Value = serde_json::from_slice(&body)?;
    assert_eq!(listed["total"], json!(1));
    assert_eq!(listed["limit"], json!(50));
    assert_eq!(listed["offset"], json!(0));
    assert_eq!(listed["items"][0]["id"], json!(rule_id));
    assert_eq!(
        listed["items"][0]["profile_ids"],
        json!([profile_b.to_string(), profile_a.to_string()])
    );

    let path = format!("{RULES}/{rule_id}");
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));

    let replace = json!({
        "match": {"tag_ids": [TAG_A]},
        "enabled": false,
        "profile_ids": [profile_a],
        "allow_empty": true,
    });
    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(&replace.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let replaced: Value = serde_json::from_slice(&body)?;
    assert_eq!(replaced["canonical_match"], json!({"tag_ids": [TAG_A]}));
    assert_eq!(replaced["enabled"], json!(false));
    assert_eq!(replaced["profile_ids"], json!([profile_a.to_string()]));

    let invalid_drafts = [
        // Unknown match key: the 249 vocabulary admits nothing else.
        json!({"match": {"name": ["db-01"]}, "enabled": true, "profile_ids": [profile_a]}),
        // The match must be an object, not an array.
        json!({"match": [], "enabled": true, "profile_ids": [profile_a]}),
        // A non-canonical kind alias is refused.
        json!({"match": {"kind": ["vm"]}, "enabled": true, "profile_ids": [profile_a]}),
        // The profile set must not be empty.
        json!({"match": {}, "enabled": true, "profile_ids": []}),
        // The profile set must be distinct.
        json!({"match": {}, "enabled": true, "profile_ids": [profile_a, profile_a]}),
        // The profile set must reference existing profiles.
        json!({"match": {}, "enabled": true, "profile_ids": [Uuid::now_v7()]}),
    ];
    for draft in invalid_drafts {
        let (status, body) =
            request(&app, "POST", RULES, Some(&draft.to_string()), Some(&cookie)).await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{draft}: {}",
            body_text(&body)
        );
        let error: Value = serde_json::from_slice(&body)?;
        assert_eq!(error["code"], json!("VALIDATION_ERROR"), "{draft}");
    }
    assert_eq!(rule_count(pool).await?, 1, "no invalid draft was written");

    let missing = Uuid::now_v7();
    let (status, body) = request(
        &app,
        "PUT",
        &format!("{RULES}/{missing}"),
        Some(&replace.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "{}", body_text(&body));

    let (status, _) = request(&app, "DELETE", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = request(&app, "DELETE", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A zero-match rule needs `allow_empty`; a refused save writes nothing and a
/// refused replacement leaves the stored document untouched. A denied caller
/// cannot read or mutate, and a write-only caller gets no implicit visibility.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn target_rule_zero_match_guard_permissions_and_atomicity() -> TestResult {
    let harness = crate::isolated_app::harness("pip250_guard", 3).await?;
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let pool = &harness.state.db_pool;
    let prefix = unique_prefix("guard");
    let (host_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, host_id, &format!("{prefix}-a")).await?;
    let profile_id = seed_profile(pool, &format!("{prefix}-profile"), &[("node", true)]).await?;

    // A caller with no Monitoring grant can neither read nor mutate.
    let (denied_id, denied_name) = seed_local_user(pool).await?;
    let denied = login(&app, &denied_name).await?;
    for (method, path) in [
        ("GET", RULES.to_string()),
        ("POST", RULES.to_string()),
        ("PUT", format!("{RULES}/{}", Uuid::now_v7())),
        ("DELETE", format!("{RULES}/{}", Uuid::now_v7())),
    ] {
        let body = matches!(method, "POST" | "PUT").then(|| {
            json!({"match": {}, "enabled": true, "profile_ids": [profile_id]}).to_string()
        });
        let (status, response) =
            request(&app, method, &path, body.as_deref(), Some(&denied)).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {path}: {}",
            body_text(&response)
        );
    }
    assert_eq!(
        rule_count(pool).await?,
        0,
        "the denied caller wrote nothing"
    );
    assert!(!denied_id.is_nil());

    // A rule matching no visible host is a validation error, not a save.
    let zero_match = json!({
        "match": {"kind": ["virtual_machine"]},
        "enabled": true,
        "profile_ids": [profile_id],
    });
    let (status, body) = request(
        &app,
        "POST",
        RULES,
        Some(&zero_match.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let error: Value = serde_json::from_slice(&body)?;
    assert_eq!(error["code"], json!("VALIDATION_ERROR"));
    assert_eq!(rule_count(pool).await?, 0, "the refused save wrote nothing");

    let mut allowed = zero_match.clone();
    allowed["allow_empty"] = json!(true);
    let (status, body) = request(
        &app,
        "POST",
        RULES,
        Some(&allowed.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    assert_eq!(rule_count(pool).await?, 1);

    // A matching rule, then a refused replacement to zero matches: the stored
    // document must stay the previous one.
    let matching = json!({
        "match": {},
        "enabled": true,
        "profile_ids": [profile_id],
    });
    let (status, body) = request(
        &app,
        "POST",
        RULES,
        Some(&matching.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let created: Value = serde_json::from_slice(&body)?;
    let rule_id = created["id"].as_str().ok_or("created rule id")?.to_string();
    let path = format!("{RULES}/{rule_id}");

    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(&zero_match.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let (status, body) = request(&app, "GET", &path, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let unchanged: Value = serde_json::from_slice(&body)?;
    assert_eq!(unchanged["canonical_match"], json!({}));

    let (status, body) = request(
        &app,
        "PUT",
        &path,
        Some(&allowed.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let replaced: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        replaced["canonical_match"],
        json!({"kind": ["virtual_machine"]})
    );

    // A write-only caller sees no host: saving without `allow_empty` is refused
    // and the explicit opt-in succeeds. No target read grant was added.
    let (writer_id, writer_name) = seed_local_user(pool).await?;
    grant_policy(pool, writer_id, &["CREATE"], &["MONITORING"], json!([])).await?;
    let writer = login(&app, &writer_name).await?;
    let (status, body) = request(
        &app,
        "POST",
        RULES,
        Some(&matching.to_string()),
        Some(&writer),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let (status, body) = request(
        &app,
        "POST",
        RULES,
        Some(&allowed.to_string()),
        Some(&writer),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Preview counts and the matched-host sample: status-filtered and no-target
/// hosts stay in the count and the sample with their canonical reason, per-field
/// explain echoes only canonical rule values, and row visibility hides hosts.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn target_rule_preview_counts_sample_explain_and_visibility() -> TestResult {
    let harness = crate::isolated_app::harness("pip250_preview", 4).await?;
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let pool = &harness.state.db_pool;
    let prefix = unique_prefix("preview");
    let (active_id, _) = seed_device(pool, &prefix).await?;
    let (planned_id, _) = seed_device(pool, &prefix).await?;
    let (second_active_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, active_id, &format!("{prefix}-a-active")).await?;
    rename_device(pool, planned_id, &format!("{prefix}-b-planned")).await?;
    rename_device(pool, second_active_id, &format!("{prefix}-c-active")).await?;
    set_device_status(pool, planned_id, "planned").await?;
    sqlx::query("INSERT INTO inventory_tag (id, name, slug) VALUES ($1, $2, $2)")
        .bind(Uuid::parse_str(TAG_A)?)
        .bind(format!("{prefix}-tag"))
        .execute(pool)
        .await?;
    set_device_tags(pool, active_id, &[TAG_A]).await?;
    let node_profile = seed_profile(pool, &format!("{prefix}-node"), &[("node", true)]).await?;

    let draft = json!({
        "match": {},
        "enabled": true,
        "profile_ids": [node_profile],
    });
    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let preview: Value = serde_json::from_slice(&body)?;
    assert_eq!(preview["canonical_match"], json!({}));
    assert_eq!(preview["matched_host_count"], json!(3));
    assert_eq!(preview["scrape_eligible_host_count"], json!(2));
    assert_eq!(preview["target_count"], json!(2));
    assert_eq!(preview["has_more"], json!(false));
    let hosts = preview["hosts"].as_array().ok_or("preview hosts")?;
    assert_eq!(hosts.len(), 3, "the sample covers every matched host");
    assert_eq!(hosts[0]["host_id"], json!(active_id.to_string()));
    assert_eq!(hosts[0]["matched"], json!(true));
    assert_eq!(hosts[0]["scrape_eligible"], json!(true));
    assert_eq!(hosts[0]["target_count"], json!(1));
    assert_eq!(hosts[0]["reason"], Value::Null);
    assert_eq!(hosts[1]["host_id"], json!(planned_id.to_string()));
    assert_eq!(hosts[1]["scrape_eligible"], json!(false));
    assert_eq!(hosts[1]["reason"], json!("status_filtered"));
    assert_eq!(hosts[1]["target_count"], json!(0));
    assert_eq!(hosts[2]["scrape_eligible"], json!(true));

    // Paging is applied to the matched-host sample, not to the eligible set.
    let first_page = format!("{PREVIEW}?limit=1&offset=0");
    let (status, body) = request(
        &app,
        "POST",
        &first_page,
        Some(&draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["hosts"].as_array().ok_or("page hosts")?.len(), 1);
    assert_eq!(page["limit"], json!(1));
    assert_eq!(page["offset"], json!(0));
    assert_eq!(page["has_more"], json!(true));
    let last_page = format!("{PREVIEW}?limit=1&offset=2");
    let (status, body) = request(
        &app,
        "POST",
        &last_page,
        Some(&draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let page: Value = serde_json::from_slice(&body)?;
    assert_eq!(page["has_more"], json!(false));

    // Per-field explain: constrained fields only, canonical rule values only.
    let explained_draft = json!({
        "match": {"kind": ["device"], "tag_ids": [TAG_A], "status": ["Active"]},
        "enabled": true,
        "profile_ids": [node_profile],
    });
    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&explained_draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let explained: Value = serde_json::from_slice(&body)?;
    assert_eq!(explained["matched_host_count"], json!(1));
    let hosts = explained["hosts"].as_array().ok_or("explained hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(
        hosts[0]["explain"]["fields"],
        json!([
            {"field": "kind", "matched_values": ["device"]},
            {"field": "tag_ids", "matched_values": [TAG_A]},
            {"field": "status", "matched_values": ["active"]},
        ])
    );

    // A visible host that does not match is still explained for one host_id.
    let host_path = format!("{PREVIEW}?host_id={planned_id}");
    let (status, body) = request(
        &app,
        "POST",
        &host_path,
        Some(&explained_draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let single: Value = serde_json::from_slice(&body)?;
    assert_eq!(single["matched_host_count"], json!(0));
    let hosts = single["hosts"].as_array().ok_or("single host")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["matched"], json!(false));
    assert_eq!(
        hosts[0]["explain"]["fields"],
        json!([{"field": "kind", "matched_values": ["device"]}])
    );

    // An invisible host id and an absent one answer the same 404 for the acting
    // caller, and a restricted preview never counts hidden hosts.
    let (reader_id, reader_name) = seed_local_user(pool).await?;
    grant_policy(pool, reader_id, &["READ"], &["MONITORING"], json!([])).await?;
    grant_policy(
        pool,
        reader_id,
        &["READ"],
        &["CONNECTION_TARGET"],
        json!([active_id.to_string()]),
    )
    .await?;
    let reader = login(&app, &reader_name).await?;

    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&reader),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let restricted: Value = serde_json::from_slice(&body)?;
    assert_eq!(restricted["matched_host_count"], json!(1));
    let hosts = restricted["hosts"].as_array().ok_or("restricted hosts")?;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0]["host_id"], json!(active_id.to_string()));
    assert!(
        !body_text(&body).contains(&format!("{prefix}-b-planned")),
        "a hidden host label must not appear"
    );

    let hidden = format!("{PREVIEW}?host_id={planned_id}");
    let (hidden_status, hidden_body) = request(
        &app,
        "POST",
        &hidden,
        Some(&draft.to_string()),
        Some(&reader),
    )
    .await?;
    let absent = format!("{PREVIEW}?host_id={}", Uuid::now_v7());
    let (absent_status, absent_body) = request(
        &app,
        "POST",
        &absent,
        Some(&draft.to_string()),
        Some(&reader),
    )
    .await?;
    assert_eq!(
        hidden_status,
        StatusCode::NOT_FOUND,
        "{}",
        body_text(&hidden_body)
    );
    assert_eq!(
        absent_status,
        StatusCode::NOT_FOUND,
        "{}",
        body_text(&absent_body)
    );
    let hidden_error: Value = serde_json::from_slice(&hidden_body)?;
    let absent_error: Value = serde_json::from_slice(&absent_body)?;
    assert_eq!(hidden_error["message"], absent_error["message"]);
    assert_eq!(hidden_error["code"], json!("NOT_FOUND"));

    // A disabled draft still counts matches and reports the canonical reason.
    let disabled_draft = json!({
        "match": {},
        "enabled": false,
        "profile_ids": [node_profile],
    });
    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&disabled_draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let disabled: Value = serde_json::from_slice(&body)?;
    assert_eq!(disabled["matched_host_count"], json!(3));
    assert_eq!(disabled["scrape_eligible_host_count"], json!(2));
    assert_eq!(disabled["target_count"], json!(0));
    assert!(
        disabled["hosts"]
            .as_array()
            .ok_or("disabled hosts")?
            .iter()
            .filter(|host| host["scrape_eligible"] == json!(true))
            .all(|host| host["reason"] == json!("disabled_assignment"))
    );

    // An eligible host whose profile emits no address-target keeps its count and
    // reports `no_target` instead of disappearing from the sample.
    sqlx::query(
        "UPDATE monitoring_exporter SET default_target_source = 'interface_addresses' WHERE slug = 'process'",
    )
    .execute(pool)
    .await?;
    let addressless_profile =
        seed_profile(pool, &format!("{prefix}-addressless"), &[("process", true)]).await?;
    let addressless_draft = json!({
        "match": {"kind": ["device"]},
        "enabled": true,
        "profile_ids": [addressless_profile],
    });
    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&addressless_draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let addressless: Value = serde_json::from_slice(&body)?;
    assert_eq!(addressless["matched_host_count"], json!(3));
    assert_eq!(addressless["scrape_eligible_host_count"], json!(2));
    assert_eq!(addressless["target_count"], json!(0));
    assert!(
        addressless["hosts"]
            .as_array()
            .ok_or("addressless hosts")?
            .iter()
            .filter(|host| host["scrape_eligible"] == json!(true))
            .all(|host| host["reason"] == json!("no_target"))
    );

    // An unknown match key is rejected before any scan.
    let unknown = json!({
        "match": {"name": ["db-01"]},
        "enabled": true,
        "profile_ids": [node_profile],
    });
    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&unknown.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The draft preview's targets are the saved rule's service-discovery render,
/// and both scan and target budget overflow refuse the whole request.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn target_rule_preview_matches_saved_rule_and_refuses_budget_overflow() -> TestResult {
    let harness = crate::isolated_app::harness("pip250_pipeline", 15).await?;
    let app = harness.app.clone();
    let cookie = harness.cookie.clone();
    let pool = &harness.state.db_pool;
    let prefix = unique_prefix("pipeline");
    let (active_id, _) = seed_device(pool, &prefix).await?;
    let (planned_id, _) = seed_device(pool, &prefix).await?;
    rename_device(pool, active_id, &format!("{prefix}-a-active")).await?;
    rename_device(pool, planned_id, &format!("{prefix}-b-planned")).await?;
    set_device_status(pool, planned_id, "planned").await?;
    clear_global_assignments(pool).await?;
    let profile_id = seed_profile(
        pool,
        &format!("{prefix}-profile"),
        &[("node", true), ("process", true)],
    )
    .await?;

    let draft = json!({
        "match": {},
        "enabled": true,
        "profile_ids": [profile_id],
    });
    let (status, body) = request(
        &app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let preview: Value = serde_json::from_slice(&body)?;
    assert_eq!(preview["matched_host_count"], json!(2));
    assert_eq!(preview["scrape_eligible_host_count"], json!(1));
    assert_eq!(preview["target_count"], json!(2));
    let preview_targets = preview["hosts"][0]["targets"]
        .as_array()
        .ok_or("preview targets")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(preview_targets.len(), 2);

    let (status, body) =
        request(&app, "POST", RULES, Some(&draft.to_string()), Some(&cookie)).await?;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));

    let (status, body) = request(&app, "GET", SD_PREVIEW, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let render: Value = serde_json::from_slice(&body)?;
    assert_eq!(render["targets_count"], json!(preview_targets.len()));
    let rendered_targets = render["groups"]
        .as_array()
        .ok_or("render groups")?
        .iter()
        .flat_map(|group| {
            group["targets"]
                .as_array()
                .map(|targets| {
                    targets
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    let mut sorted_preview = preview_targets.clone();
    let mut sorted_render = rendered_targets.clone();
    sorted_preview.sort();
    sorted_render.sort();
    assert_eq!(
        sorted_preview, sorted_render,
        "the preview must render the saved rule's targets for the same host"
    );

    // Target budget: two materialized targets exceed a budget of one.
    let (budget_state, budget_app) =
        app_with_settings(&harness, |settings| settings.monitoring.sd_max_limit = 1);
    let budget_pool = budget_state.db_pool.clone();
    let (status, body) = request(
        &budget_app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let error: Value = serde_json::from_slice(&body)?;
    assert_eq!(error["code"], json!("VALIDATION_ERROR"));
    assert_eq!(
        error["message"],
        json!("Service discovery target budget exceeded")
    );

    // Scan budget: eleven visible candidates exceed the ten-host scan budget.
    for _ in 0..9 {
        seed_device(&budget_pool, &prefix).await?;
    }
    let (status, body) = request(
        &budget_app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let error: Value = serde_json::from_slice(&body)?;
    assert_eq!(error["code"], json!("VALIDATION_ERROR"));
    assert_eq!(
        error["message"],
        json!("Service discovery scan budget exceeded")
    );

    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn target_rule_preview_keeps_additive_targets_and_bounds_profile_items() -> TestResult {
    let harness = crate::isolated_app::harness("pip250_items", 14).await?;
    let pool = &harness.state.db_pool;
    let prefix = unique_prefix("items");
    seed_device(pool, &prefix).await?;
    clear_global_assignments(pool).await?;
    let profile_id = seed_profile(pool, &format!("{prefix}-first"), &[("node", true)]).await?;
    let second_profile = seed_profile(pool, &format!("{prefix}-second"), &[("node", true)]).await?;
    let draft = json!({"match": {}, "enabled": true, "profile_ids": [profile_id, second_profile]});
    let (status, body) = request(
        &harness.app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let preview: Value = serde_json::from_slice(&body)?;
    assert_eq!(preview["matched_host_count"], json!(1));
    assert_eq!(
        preview["target_count"],
        json!(2),
        "materialized targets are additive before dedup"
    );
    let targets = preview["hosts"][0]["targets"].as_array().ok_or("targets")?;
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0], targets[1]);

    sqlx::query(
        "INSERT INTO monitoring_profile_item (profile_id, exporter_id, job, sort_order) SELECT $1, e.id, 'pip250-item-' || n::text, n FROM monitoring_exporter e CROSS JOIN generate_series(2, 512) n WHERE e.slug = 'node'",
    ).bind(profile_id).execute(pool).await?;
    let (status, body) = request(
        &harness.app,
        "POST",
        PREVIEW,
        Some(&draft.to_string()),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let error: Value = serde_json::from_slice(&body)?;
    assert_eq!(error["code"], json!("VALIDATION_ERROR"));
    let mut oversized_write = draft.clone();
    oversized_write["allow_empty"] = json!(true);
    let (status, body) = request(
        &harness.app,
        "POST",
        RULES,
        Some(&oversized_write.to_string()),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "allow_empty must not save a profile set that exceeds the resolution budget: {}",
        body_text(&body)
    );
    assert_eq!(
        rule_count(pool).await?,
        0,
        "a refused oversized rule writes nothing"
    );
    let healthy = json!({
        "match": {}, "enabled": true, "profile_ids": [second_profile], "allow_empty": true,
    });
    let (status, body) = request(
        &harness.app,
        "POST",
        RULES,
        Some(&healthy.to_string()),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{}", body_text(&body));
    let saved: Value = serde_json::from_slice(&body)?;
    let path = format!("{RULES}/{}", saved["id"].as_str().ok_or("saved rule id")?);
    let (status, body) = request(
        &harness.app,
        "PUT",
        &path,
        Some(&oversized_write.to_string()),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", body_text(&body));
    let (status, body) = request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
    assert_eq!(status, StatusCode::OK, "{}", body_text(&body));
    let unchanged: Value = serde_json::from_slice(&body)?;
    assert_eq!(unchanged["profile_ids"], json!([second_profile]));
    assert_eq!(rule_count(pool).await?, 1);
    crate::isolated_app::shutdown(harness).await?;
    Ok(())
}
