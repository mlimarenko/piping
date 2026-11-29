use super::*;
use piping_backend::contexts::sync::domain::{Provider, ProviderType};
use piping_backend::contexts::sync::infrastructure::{ProviderRepository, SqlxProviderRepository};

const NIL_UUID: &str = "00000000-0000-0000-0000-000000000000";

#[tokio::test]
#[ignore]
async fn put_secrets_value_returns_204() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let body = serde_json::json!({ "value": "secret-value-123" }).to_string();
    let (status, body_bytes) = request(
        &app,
        "PUT",
        &format!("/api/v1/secrets/{}/value", TEST_SECRET_ID),
        Some(&body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body_bytes.is_empty());
}

#[tokio::test]
#[ignore]
async fn delete_secrets_value_returns_204() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    // Ensure value exists first
    let put_body = serde_json::json!({ "value": "to-delete" }).to_string();
    let (_, _) = request(
        &app,
        "PUT",
        &format!("/api/v1/secrets/{}/value", TEST_SECRET_ID),
        Some(&put_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v1/secrets/{}/value", TEST_SECRET_ID),
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::NO_CONTENT);
}

// --- Auth: logout ---

#[tokio::test]
#[ignore]
async fn post_auth_logout_returns_200() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let (status, _) = request(&app, "POST", "/api/v1/auth/logout", None, Some(&cookie))
        .await
        .expect("request");

    assert!(
        status == StatusCode::OK || status == StatusCode::NO_CONTENT,
        "expected 200 or 204, got {}",
        status
    );
}

// --- Audit: filters ---

#[tokio::test]
#[ignore]
async fn get_audit_events_with_filters_returns_200() {
    let state = build_test_app_state().await.expect("app state");
    let pool = state.db_pool.clone();
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/audit/events?limit=5&offset=0",
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert!(json.get("items").is_some());
    assert!(json.get("total").is_some());

    let event_id = Uuid::now_v7();
    let target_id = Uuid::now_v7();
    let marker = format!("audit-filter-{}", unique_suffix());
    sqlx::query(
        r#"
        INSERT INTO audit_event (
            id,
            event_type,
            actor_id,
            target_type,
            target_id,
            metadata,
            created_at
        )
         VALUES ($1, $4, NULL, 'organization', $2, $3, NOW())
        "#,
    )
    .bind(event_id)
    .bind(target_id)
    .bind(serde_json::json!({
        "decision": "allowed",
        "status": "success",
        "summary": marker,
        "tool": "piping.connection_target.inspect",
        "tool_group": "target_diagnostics",
        "protocol": "ssh",
        "risk": "interactive_session",
    }))
    .bind(&marker)
    .execute(&pool)
    .await
    .expect("insert filter audit event");

    let filter_path = format!(
        "/api/v1/audit/events?q={marker}&outcome=unknown&target_type=organization&target_id={target_id}&limit=10"
    );
    let (filter_status, filter_body) = request(&app, "GET", &filter_path, None, Some(&cookie))
        .await
        .expect("filtered audit request");

    assert_eq!(filter_status, StatusCode::OK);
    let filter_json: serde_json::Value = serde_json::from_slice(&filter_body).expect("json");
    let filtered_items = filter_json
        .get("items")
        .and_then(|value| value.as_array())
        .expect("filtered audit items");
    assert!(
        filtered_items.iter().any(|item| {
            item.get("id")
                .and_then(|value| value.as_str())
                .is_some_and(|id| id == event_id.to_string())
        }),
        "identity search, unknown outcome and target filters must find the inserted audit event"
    );

    let (lookup_status, lookup_body) = request(
        &app,
        "GET",
        &format!("/api/v1/audit/targets?target_type=organization&search={target_id}&limit=10"),
        None,
        Some(&cookie),
    )
    .await
    .expect("audit target lookup request");

    assert_eq!(lookup_status, StatusCode::OK);
    let lookup_json: serde_json::Value = serde_json::from_slice(&lookup_body).expect("json");
    let lookup_items = lookup_json
        .get("items")
        .and_then(|value| value.as_array())
        .expect("audit lookup items");
    assert!(
        lookup_items.iter().any(|item| {
            item.get("kind").and_then(|value| value.as_str()) == Some("organization")
                && item
                    .get("label")
                    .and_then(|value| value.as_str())
                    .is_some_and(|label| label == target_id.to_string())
        }),
        "audit target lookup must search recorded identities"
    );
}

#[tokio::test]
#[ignore]
async fn get_sync_job_report_returns_200_or_404() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let (status, _) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{NIL_UUID}/report"),
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert!(status == StatusCode::OK || status == StatusCode::NOT_FOUND);
}

// --- Connections: create session (400 without valid host) ---

#[tokio::test]
#[ignore]
async fn post_connections_sessions_missing_host_returns_400() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let body = serde_json::json!({
        "target_id": NIL_UUID,
        "protocol": "ssh"
    })
    .to_string();

    let (status, body_bytes) = request(
        &app,
        "POST",
        "/api/v1/connections/sessions",
        Some(&body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert!(status == StatusCode::BAD_REQUEST || status == StatusCode::NOT_FOUND);
    let _json: serde_json::Value = serde_json::from_slice(&body_bytes).expect("json");
}

// --- Admin: full CRUD users, groups, roles ---

#[tokio::test]
#[ignore]
async fn admin_users_crud() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let suffix = unique_suffix();
    let username = format!("test-user-{}", suffix);
    let create_body = serde_json::json!({
        "username": username,
        "email": format!("{}@test.local", username),
        "status": "active",
        "auth_source": "local"
    })
    .to_string();

    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/admin/access-control/users",
        Some(&create_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
    let created: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let id = created.get("id").and_then(|v| v.as_str()).expect("user id");

    let update_body = serde_json::json!({
        "username": format!("{}-updated", username),
        "email": format!("{}-updated@test.local", username),
        "status": "inactive",
        "auth_source": "local"
    })
    .to_string();

    let (status, _) = request(
        &app,
        "PUT",
        &format!("/api/v1/admin/access-control/users/{}", id),
        Some(&update_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/users/{}", id),
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
#[ignore]
async fn admin_groups_crud() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let suffix = unique_suffix();
    let name = format!("test-group-{}", suffix);
    let create_body = serde_json::json!({ "name": name }).to_string();

    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/admin/access-control/groups",
        Some(&create_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
    let created: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let id = created
        .get("id")
        .and_then(|v| v.as_str())
        .expect("group id");

    let update_body = serde_json::json!({ "name": format!("{}-updated", name) }).to_string();
    let (status, _) = request(
        &app,
        "PUT",
        &format!("/api/v1/admin/access-control/groups/{}", id),
        Some(&update_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/groups/{}", id),
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
#[ignore]
async fn admin_roles_crud() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let suffix = unique_suffix();
    let name = format!("test-role-{}", suffix);
    let create_body = serde_json::json!({ "name": name, "description": "test" }).to_string();

    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/admin/access-control/roles",
        Some(&create_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
    let created: serde_json::Value = serde_json::from_slice(&body).expect("json");
    let id = created.get("id").and_then(|v| v.as_str()).expect("role id");

    let update_body = serde_json::json!({
        "name": format!("{}-updated", name),
        "description": "updated"
    })
    .to_string();

    let (status, _) = request(
        &app,
        "PUT",
        &format!("/api/v1/admin/access-control/roles/{}", id),
        Some(&update_body),
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(
        &app,
        "DELETE",
        &format!("/api/v1/admin/access-control/roles/{}", id),
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::OK);
}

// --- Error cases: 401, 404 ---

#[tokio::test]
#[ignore]
async fn get_admin_users_unauthorized_returns_401() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);

    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/admin/access-control/users",
        None,
        None,
    )
    .await
    .expect("request");

    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "expected 401 or 403, got {}",
        status
    );
}

#[tokio::test]
#[ignore]
async fn get_inventory_tenant_groups_unauthorized_returns_401() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);

    let (status, _) = request(&app, "GET", "/api/v1/inventory/tenant_groups", None, None)
        .await
        .expect("request");

    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "expected 401 or 403, got {}",
        status
    );
}

#[tokio::test]
#[ignore]
async fn get_inventory_nonexistent_returns_404() {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("login");

    let (status, body_bytes) = request(
        &app,
        "GET",
        &format!("/api/v1/inventory/tenant_groups/{NIL_UUID}"),
        None,
        Some(&cookie),
    )
    .await
    .expect("request");

    assert_eq!(status, StatusCode::NOT_FOUND);
    let json: serde_json::Value = serde_json::from_slice(&body_bytes).expect("json");
    assert_eq!(
        json.get("code").and_then(|value| value.as_str()),
        Some("NOT_FOUND")
    );
}

/// A run's coverage is read evidence for the provider it synchronises, not a
/// property of the inventory a caller happens to see.
///
/// A collection-wide inventory reader receives the typed projection — state and
/// closed reasons only, never entity detail. A principal whose inventory read is
/// scoped to other objects is refused before any job evidence is serialised, so
/// one provider's read result never leaks through a narrower grant.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn sync_job_coverage_requires_collection_inventory_read() {
    let harness = crate::isolated_app::harness("pip471_coverage", 1)
        .await
        .expect("isolated app");
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();
    let suffix = unique_suffix();

    let provider = Uuid::now_v7();
    let provider_name = format!("pip471-{suffix}");
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: provider,
            domain_id: provider,
            name: provider_name,
            provider_type: ProviderType::Netbox,
            config: serde_json::json!({}),
            is_enabled: true,
        })
        .await
        .expect("sync provider");

    // What the offline transfer persists: commit counters and the artifact's
    // capability token, with no live-traversal receipt behind them.
    let job = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,finished_at,stats) \
         VALUES ($1,$2,$3,'completed',now(),now(),$4)",
    )
    .bind(job)
    .bind(provider)
    .bind("00000000-0000-0000-0000-000000000001:1")
    .bind(serde_json::json!({
        "extracted": 3,
        "committed": 3,
        "source_capability": "present",
        "origin": {"kind": "offline_transfer"},
    }))
    .execute(&pool)
    .await
    .expect("sync job");

    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{job}"),
        None,
        Some(&admin),
    )
    .await
    .expect("admin job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(
        body["coverage"]["state"],
        serde_json::json!("unknown"),
        "a transfer commit never proves a live read: {body}"
    );
    assert_eq!(
        body["coverage"]["reasons"],
        serde_json::json!(["offline_or_unverified_receipt"])
    );
    assert!(
        body["coverage"].get("traversed").is_none()
            && body["coverage"].get("withheld").is_none()
            && body["coverage"].get("records").is_none(),
        "the projection publishes no entity or record detail: {body}"
    );

    // Inventory READ scoped to an unrelated object: a real product grant that
    // names no provider.
    let other_object = Uuid::now_v7();
    let role = Uuid::now_v7();
    let user = Uuid::now_v7();
    let username = format!("pip471-scoped-{suffix}");
    sqlx::query("INSERT INTO rbac_role (id, name, description) VALUES ($1, $2, NULL)")
        .bind(role)
        .bind(&username)
        .execute(&pool)
        .await
        .expect("role");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(&pool)
    .await
    .expect("user");
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(&pool)
    .await
    .expect("credential");
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id, user_id, group_id, role_id) \
         VALUES ($1, $2, NULL, $3)",
    )
    .bind(Uuid::now_v7())
    .bind(user)
    .bind(role)
    .execute(&pool)
    .await
    .expect("role assignment");

    let policy = serde_json::json!({
        "name": format!("pip471-scoped-{suffix}"),
        "description": null,
        "effect": "allow",
        "actions": ["READ"],
        "resource_types": ["INVENTORY"],
        "constraints": null,
        "subjects": [format!("role:{role}")],
        "resources": [format!("inventory:{other_object}")],
        "enabled": true,
    });
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(&policy.to_string()),
        Some(&admin),
    )
    .await
    .expect("policy create");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    let scoped = login_and_get_cookie(&app, &username, TEST_ADMIN_PASSWORD)
        .await
        .expect("scoped login");
    for path in [
        format!("/api/v1/sync/jobs/{job}"),
        format!("/api/v1/sync/jobs/{job}/report"),
        format!("/api/v1/sync/jobs/latest?provider_id={provider}"),
        format!("/api/v1/sync/jobs?provider_id={provider}"),
        "/api/v1/sync/jobs?provider_id=invalid".to_string(),
    ] {
        let (status, body) = request(&app, "GET", &path, None, Some(&scoped))
            .await
            .expect("scoped job read");
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an object-scoped inventory grant must not reach provider run evidence at {path}: {}",
            String::from_utf8_lossy(&body)
        );
        let body = String::from_utf8_lossy(&body);
        assert!(
            !body.contains("coverage")
                && !body.contains("census")
                && !body.contains(job.to_string().as_str())
                && !body.contains("\"total\"")
                && !body.contains("offline_or_unverified_receipt"),
            "a refused read must not carry run evidence: {body}"
        );
    }

    for (effect, resources) in [
        ("allow", vec!["inventory:*".to_string()]),
        ("deny", vec![format!("inventory:{other_object}")]),
    ] {
        let policy = serde_json::json!({
            "name": format!("pip474-{effect}-{suffix}"),
            "description": null,
            "effect": effect,
            "actions": ["READ"],
            "resource_types": ["INVENTORY"],
            "constraints": null,
            "subjects": [format!("role:{role}")],
            "resources": resources,
            "enabled": true,
        });
        let (status, body) = request(
            &app,
            "POST",
            "/api/v1/admin/access-control/policies",
            Some(&policy.to_string()),
            Some(&admin),
        )
        .await
        .expect("policy");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        if effect == "allow" {
            let (status, body) = request(
                &app,
                "GET",
                &format!("/api/v1/sync/jobs?provider_id={provider}"),
                None,
                Some(&scoped),
            )
            .await
            .expect("list with Inventory READ");
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let body: serde_json::Value = serde_json::from_slice(&body).expect("history json");
            assert_eq!(body["total"], 1);
            assert_eq!(body["items"][0]["id"], job.to_string());
        }
    }
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs?provider_id={provider}"),
        None,
        Some(&scoped),
    )
    .await
    .expect("denied list");
    assert_eq!(status, StatusCode::FORBIDDEN);
    let body = String::from_utf8_lossy(&body);
    assert!(!body.contains(job.to_string().as_str()) && !body.contains("\"total\""));

    crate::isolated_app::shutdown(harness)
        .await
        .expect("shutdown");
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn sync_job_list_is_provider_bounded_and_keeps_total_on_empty_tail() {
    let harness = crate::isolated_app::harness("pip474_jobs", 42)
        .await
        .expect("isolated app");
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();
    let providers = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
    for id in providers {
        SqlxProviderRepository::new(pool.clone())
            .create(Provider {
                id,
                domain_id: id,
                name: format!("pip474-{id}"),
                provider_type: ProviderType::Netbox,
                config: serde_json::json!({}),
                is_enabled: true,
            })
            .await
            .expect("provider");
    }
    let mut ids = Vec::new();
    for provider in [providers[0], providers[0], providers[0], providers[1]] {
        let id = Uuid::now_v7();
        sqlx::query("INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,finished_at,stats) VALUES ($1,$2,$3,'completed','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',$4)")
            .bind(id).bind(provider).bind("00000000-0000-0000-0000-000000000001:1")
            .bind(serde_json::json!({"private": "do-not-publish"}))
            .execute(&pool).await.expect("job");
        if provider == providers[0] {
            ids.push(id.to_string());
        }
    }
    ids.sort_by(|a, b| b.cmp(a));
    for (offset, expected) in [
        (0, &ids[0..2]),
        (2, &ids[2..3]),
        (4, &ids[0..0]),
        (1_000_001, &ids[0..0]),
    ] {
        let path = format!(
            "/api/v1/sync/jobs?provider_id={}&limit=2&offset={offset}",
            providers[0]
        );
        let (status, body) = request(&app, "GET", &path, None, Some(&admin))
            .await
            .expect("list");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["total"], 3);
        assert_eq!(body["limit"], 2);
        assert_eq!(body["offset"], offset);
        let items = body["items"].as_array().expect("items");
        let actual: Vec<&str> = items
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            actual,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
        for item in items {
            let object = item.as_object().unwrap();
            assert_eq!(object.len(), 5);
            assert!(
                object.contains_key("mapping_version")
                    && object.contains_key("status")
                    && object.contains_key("started_at")
                    && object.contains_key("finished_at")
            );
        }
    }
    for (provider, total) in [(providers[1], 1), (providers[2], 0)] {
        let path = format!("/api/v1/sync/jobs?provider_id={provider}");
        let (status, body) = request(&app, "GET", &path, None, Some(&admin))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["total"],
            total
        );
    }
    for (query, expected) in [
        ("".to_string(), StatusCode::BAD_REQUEST),
        ("?provider_id=invalid".to_string(), StatusCode::BAD_REQUEST),
        (
            format!("?provider_id={}", Uuid::now_v7()),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("?provider_id={}&limit=0", providers[0]),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("?provider_id={}&offset=-1", providers[0]),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("?provider_id={}&offset=9223372036854775808", providers[0]),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, _) = request(
            &app,
            "GET",
            &format!("/api/v1/sync/jobs{query}"),
            None,
            Some(&admin),
        )
        .await
        .unwrap();
        assert_eq!(status, expected);
    }
    crate::isolated_app::shutdown(harness)
        .await
        .expect("shutdown");
}

/// Counts are a census of one unchanged area, never a restatement of the
/// latest job.
///
/// A newer partial run, an offline transfer and a run of another mapping all
/// leave the area's confirmed full observation where the counted live receipt
/// put it. A proven zero survives as zero; an unproven measurement is absent
/// rather than zero.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn sync_census_reports_the_last_full_read_of_the_unchanged_area() {
    use chrono::{DateTime, Utc};

    let harness = crate::isolated_app::harness("pip471_census", 41)
        .await
        .expect("isolated app");
    let pool = harness.state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();
    let suffix = unique_suffix();

    let provider = Uuid::now_v7();
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: provider,
            domain_id: provider,
            name: format!("pip471-census-{suffix}"),
            provider_type: ProviderType::Netbox,
            config: serde_json::json!({}),
            is_enabled: true,
        })
        .await
        .expect("sync provider");

    let area = "00000000-0000-0000-0000-0000000000a1:1";
    let other_area = "00000000-0000-0000-0000-0000000000a1:2";
    // A collected full receipt: both mapped entities read, nothing withheld,
    // one positive-page count per entity.
    let counted = |pages: u64, records: u64| {
        serde_json::json!({
            "extracted": records,
            "committed": records,
            "entities_extracted": {"dcim.sites": records, "dcim.devices": 0},
            "entities_committed": {"dcim.sites": records, "dcim.devices": 0},
            "origin": {
                "kind": "live_traversal",
                "receipt": {
                    "traversed": ["dcim.sites", "dcim.devices"],
                    "withheld": [],
                    "counts": [
                        {"entity": "dcim.sites", "pages": pages, "records": records},
                        {"entity": "dcim.devices", "pages": 1, "records": 0},
                    ],
                },
            },
        })
    };

    // Insertion order and finish time both increase, so each later row is the
    // more recent run.
    let full = Uuid::now_v7();
    let partial = Uuid::now_v7();
    let legacy = Uuid::now_v7();
    let mismatched = Uuid::now_v7();
    let malformed = Uuid::now_v7();
    let other_area_full = Uuid::now_v7();
    let transfer = Uuid::now_v7();
    let rows = [
        (
            full,
            area,
            "2026-11-28T09:04:00+00:00",
            counted(2, 3),
            "the counted full read this area keeps",
        ),
        (
            partial,
            area,
            "2026-11-28T10:04:00+00:00",
            serde_json::json!({
                "extracted": 1,
                "committed": 1,
                "origin": {
                    "kind": "live_traversal",
                    "receipt": {
                        "traversed": ["dcim.sites"],
                        "withheld": ["dcim.device-bays"],
                        "counts": [
                            {"entity": "dcim.sites", "pages": 1, "records": 1},
                        ],
                    },
                },
            }),
            "a newer partial run with counts of its own",
        ),
        (
            legacy,
            area,
            "2026-11-28T10:14:00+00:00",
            serde_json::json!({
                "extracted": 2,
                "committed": 2,
                "origin": {
                    "kind": "live_traversal",
                    "receipt": {
                        "traversed": ["dcim.sites"],
                        "withheld": [],
                    },
                },
            }),
            "a full receipt persisted before the collector counted pages",
        ),
        (
            mismatched,
            area,
            "2026-11-28T10:24:00+00:00",
            serde_json::json!({
                "extracted": 2,
                "committed": 2,
                "origin": {
                    "kind": "live_traversal",
                    "receipt": {
                        "traversed": ["dcim.sites"],
                        "withheld": [],
                        "counts": [
                            {"entity": "dcim.devices", "pages": 1, "records": 0},
                        ],
                    },
                },
            }),
            "counts that do not describe the traversed entity",
        ),
        (
            malformed,
            area,
            "2026-11-28T10:34:00+00:00",
            serde_json::json!({
                "extracted": 2,
                "committed": 2,
                "origin": {
                    "kind": "live_traversal",
                    "receipt": {
                        "traversed": "dcim.sites",
                        "withheld": [],
                        "counts": [],
                    },
                },
            }),
            "a receipt whose traversed value is not an array",
        ),
        (
            other_area_full,
            other_area,
            "2026-11-28T11:04:00+00:00",
            counted(5, 9),
            "a full read of a different mapping",
        ),
        (
            transfer,
            area,
            "2026-11-28T12:04:00+00:00",
            serde_json::json!({
                "extracted": 3,
                "committed": 3,
                "origin": {"kind": "offline_transfer"},
            }),
            "an offline transfer that read no source",
        ),
    ];
    for (id, mapping, finished_at, stats, label) in rows {
        let finished_at: DateTime<Utc> = DateTime::parse_from_rfc3339(finished_at)
            .expect("fixture timestamp")
            .with_timezone(&Utc);
        sqlx::query(
            "INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,finished_at,stats) \
             VALUES ($1,$2,$3,'completed',$4,$4,$5)",
        )
        .bind(id)
        .bind(provider)
        .bind(mapping)
        .bind(finished_at)
        .bind(&stats)
        .execute(&pool)
        .await
        .unwrap_or_else(|error| panic!("{label}: {error}"));
    }

    // The area's census stays on the counted full read while a newer partial
    // run reports the same observation instead of itself.
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{partial}"),
        None,
        Some(&admin),
    )
    .await
    .expect("partial job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(body["coverage"]["state"], serde_json::json!("partial"));
    assert_eq!(body["census"]["state"], serde_json::json!("confirmed"));
    assert_eq!(
        body["census"]["observation"]["run_id"],
        serde_json::json!(full.to_string()),
        "the latest job is not the last full read: {body}"
    );
    assert_eq!(
        body["census"]["observation"]["observed_at"],
        serde_json::json!("2026-11-28T09:04:00+00:00")
    );
    assert_eq!(
        body["census"]["observation"]["mapping_version"],
        serde_json::json!(area)
    );
    assert_eq!(
        body["census"]["observation"]["resources"],
        serde_json::json!([
            {"entity": "dcim.devices", "pages": 1, "records": 0},
            {"entity": "dcim.sites", "pages": 2, "records": 3},
        ]),
        "per-object counts of the proven read, with a proven zero kept: {body}"
    );

    // A newer receipt without counts, counts that name another entity, and a
    // malformed receipt are all skipped: none of them hides the older valid
    // observation or invents a zero.
    for skipped in [legacy, mismatched, malformed] {
        let (status, body) = request(
            &app,
            "GET",
            &format!("/api/v1/sync/jobs/{skipped}"),
            None,
            Some(&admin),
        )
        .await
        .expect("skipped job read");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
        assert_eq!(
            body["census"]["observation"]["run_id"],
            serde_json::json!(full.to_string()),
            "an unproven newer receipt is not a census: {body}"
        );
    }

    // An offline transfer wrote counters without reading the source: the area's
    // census is still the older live read, and nothing is reported as zero.
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{transfer}"),
        None,
        Some(&admin),
    )
    .await
    .expect("transfer job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(body["coverage"]["state"], serde_json::json!("unknown"));
    assert_eq!(
        body["census"]["observation"]["run_id"],
        serde_json::json!(full.to_string())
    );

    // A run of another mapping is another area and never supplies this area's
    // census, even though it is newer and complete.
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{other_area_full}"),
        None,
        Some(&admin),
    )
    .await
    .expect("other area job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(
        body["census"]["observation"]["run_id"],
        serde_json::json!(other_area_full.to_string())
    );
    assert_eq!(
        body["census"]["observation"]["resources"],
        serde_json::json!([
            {"entity": "dcim.devices", "pages": 1, "records": 0},
            {"entity": "dcim.sites", "pages": 5, "records": 9},
        ])
    );

    // The proving run publishes its counts through the typed census only: the
    // raw statistics keep the receipt shape they had before this slice.
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{full}"),
        None,
        Some(&admin),
    )
    .await
    .expect("full job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(body["coverage"]["state"], serde_json::json!("complete"));
    assert_eq!(
        body["census"]["observation"]["run_id"],
        serde_json::json!(full.to_string())
    );
    assert!(
        body["stats"]["origin"]["receipt"].get("counts").is_none(),
        "counts are published only through the typed census: {body}"
    );
    assert!(
        body["stats"].get("entities_extracted").is_none(),
        "per-entity extracted counts are published only through the typed census: {body}"
    );
    assert!(
        body["stats"].get("entities_committed").is_none(),
        "per-entity committed counts are published only through the typed census: {body}"
    );

    // The bounded latest endpoint reports the provider's newest run — the
    // offline transfer — and still carries this area's last full read, not the
    // transfer's unproven counters.
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/latest?provider_id={provider}"),
        None,
        Some(&admin),
    )
    .await
    .expect("latest job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(
        body["id"],
        serde_json::json!(transfer.to_string()),
        "the bounded endpoint really returned the newest run: {body}"
    );
    assert_eq!(
        body["census"]["observation"]["run_id"],
        serde_json::json!(full.to_string()),
        "the latest job is not a census of its area: {body}"
    );

    // An area whose only run is partial proves no census at all: the state says
    // so instead of inventing zero counts.
    let bare_provider = Uuid::now_v7();
    SqlxProviderRepository::new(pool.clone())
        .create(Provider {
            id: bare_provider,
            domain_id: bare_provider,
            name: format!("pip471-census-none-{suffix}"),
            provider_type: ProviderType::Netbox,
            config: serde_json::json!({}),
            is_enabled: true,
        })
        .await
        .expect("bare provider");
    let bare_job = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO sync_job(id,provider_id,mapping_version,status,started_at,finished_at,stats) \
         VALUES ($1,$2,$3,'completed',now(),now(),$4)",
    )
    .bind(bare_job)
    .bind(bare_provider)
    .bind(area)
    .bind(serde_json::json!({
        "extracted": 1,
        "committed": 1,
        "origin": {
            "kind": "live_traversal",
            "receipt": {
                "traversed": ["dcim.sites"],
                "withheld": ["dcim.device-bays"],
                "counts": [{"entity": "dcim.sites", "pages": 1, "records": 1}],
            },
        },
    }))
    .execute(&pool)
    .await
    .expect("bare job");
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/sync/jobs/{bare_job}"),
        None,
        Some(&admin),
    )
    .await
    .expect("bare job read");
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body: serde_json::Value = serde_json::from_slice(&body).expect("job json");
    assert_eq!(body["census"]["state"], serde_json::json!("none"));
    assert!(
        body["census"].get("observation").is_none(),
        "no observation is invented for an area without a full read: {body}"
    );

    crate::isolated_app::shutdown(harness)
        .await
        .expect("shutdown");
}
