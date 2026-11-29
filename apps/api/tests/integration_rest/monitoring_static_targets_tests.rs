//! Behaviour of static monitoring target groups.
//!
//! External endpoints (Istio/NodePort/external DB) are configured as one group
//! of bare addresses and rendered in Prometheus HTTP service discovery as their
//! own target groups — never expanded over inventory hosts. These tests drive
//! the in-process router against the disposable database.

use super::*;

#[allow(
    clippy::expect_used,
    reason = "clippy.toml allow-expect-in-tests covers #[test] fns, not these shared helpers; a fixture failure must abort the calling test"
)]
async fn admin_router_and_cookie() -> (Router, String) {
    let state = build_test_app_state().await.expect("app state");
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .expect("admin login");
    (app, cookie)
}

#[allow(
    clippy::expect_used,
    reason = "shared fixture helper, outside the #[test] fns clippy.toml exempts"
)]
async fn create_exporter(app: &Router, cookie: &str, suffix: &str) -> serde_json::Value {
    let payload = serde_json::json!({
        "name": format!("Static Exporter {suffix}"),
        "slug": format!("static-{suffix}"),
    })
    .to_string();
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/monitoring/exporters",
        Some(&payload),
        Some(cookie),
    )
    .await
    .expect("create exporter request");
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create exporter body={}",
        String::from_utf8_lossy(&body)
    );
    serde_json::from_slice(&body).expect("created exporter json")
}

#[allow(
    clippy::expect_used,
    reason = "shared fixture helper, outside the #[test] fns clippy.toml exempts"
)]
async fn send_group(
    app: &Router,
    method: &str,
    uri: &str,
    cookie: &str,
    payload: &serde_json::Value,
) -> (StatusCode, Vec<u8>) {
    request(app, method, uri, Some(&payload.to_string()), Some(cookie))
        .await
        .expect("static target group request")
}

#[allow(
    clippy::expect_used,
    reason = "shared fixture helper, outside the #[test] fns clippy.toml exempts"
)]
fn body_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).to_string()
}

/// Create, read, page, preview, replace and delete one group.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn static_target_group_crud_roundtrip() -> Result<(), Box<dyn std::error::Error + Send + Sync>>
{
    let (app, cookie) = admin_router_and_cookie().await;
    let suffix = unique_suffix();
    let exporter = create_exporter(&app, &cookie, &suffix).await;
    let exporter_id = exporter["id"].as_str().ok_or("exporter id")?.to_string();
    let slug = format!("edge-{suffix}");

    let create_payload = serde_json::json!({
        "name": "Edge gateways",
        "slug": format!("Edge {suffix}"),
        "exporter_id": exporter_id,
        "description": "external HTTP endpoints",
        "owner": "platform",
        "scheme": "https",
        "default_port": 9100,
        "metrics_path": "health/metrics",
        "job": "edge-node",
        "labels": {"cluster": "edge"},
        "targets": [
            {"address": "10.20.0.10"},
            {"address": "10.20.0.11:8443", "labels": {"component": "gateway"}},
            {"address": "[2001:DB8::1]"}
        ]
    });
    let (status, body) = send_group(
        &app,
        "POST",
        "/api/v1/monitoring/static-target-groups",
        &cookie,
        &create_payload,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create: {}", body_text(&body));
    let created: serde_json::Value = serde_json::from_slice(&body)?;
    let group_id = created["group"]["id"]
        .as_str()
        .ok_or("group id")?
        .to_string();
    assert_eq!(created["group"]["slug"], serde_json::json!(slug));
    assert_eq!(created["group"]["targets_count"], serde_json::json!(3));
    assert_eq!(created["group"]["scheme"], serde_json::json!("https"));
    assert_eq!(
        created["group"]["metrics_path"],
        serde_json::json!("/health/metrics")
    );
    let addresses = created["targets"]
        .as_array()
        .ok_or("targets")?
        .iter()
        .map(|target| target["address"].as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        addresses,
        vec!["10.20.0.10", "10.20.0.11:8443", "[2001:db8::1]"]
    );

    let (status, body) = request(
        &app,
        "GET",
        &format!(
            "/api/v1/monitoring/static-target-groups?exporter_id={exporter_id}&sort=slug&order=asc"
        ),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "list: {}", body_text(&body));
    let list: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(list["total"], serde_json::json!(1));
    assert!(list["limit"].as_u64().is_some());
    let item = &list["items"][0];
    assert_eq!(item["id"], serde_json::json!(group_id));
    assert_eq!(
        item["exporter_slug"],
        serde_json::json!(format!("static-{suffix}"))
    );
    assert_eq!(item["targets_count"], serde_json::json!(3));

    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/monitoring/static-target-groups/{group_id}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "get: {}", body_text(&body));
    let detail: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(detail["group"]["id"], serde_json::json!(group_id));
    assert_eq!(detail["targets"].as_array().map(Vec::len), Some(3));

    // Preview validates a draft and renders it without writing anything.
    let preview_payload = serde_json::json!({
        "name": "Draft gateways",
        "slug": format!("draft-{suffix}"),
        "exporter_id": exporter_id,
        "default_port": 9100,
        "job": "edge-node",
        "targets": [
            {"address": "10.20.1.10"},
            {"address": "10.20.1.11:8443"}
        ]
    });
    let (status, body) = send_group(
        &app,
        "POST",
        "/api/v1/monitoring/static-target-groups/preview",
        &cookie,
        &preview_payload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "preview: {}", body_text(&body));
    let preview: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(preview["targets_count"], serde_json::json!(2));
    let preview_groups = preview["groups"].as_array().ok_or("preview groups")?;
    let mut preview_targets = preview_groups
        .iter()
        .flat_map(|group| {
            group["targets"]
                .as_array()
                .map(|targets| {
                    targets
                        .iter()
                        .filter_map(|target| target.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    preview_targets.sort();
    assert_eq!(
        preview_targets,
        vec!["10.20.1.10:9100".to_string(), "10.20.1.11:8443".to_string()]
    );
    for group in preview_groups {
        assert_eq!(
            group["labels"]["piping_target_group"],
            serde_json::json!(format!("draft-{suffix}"))
        );
        assert!(
            group["labels"]["piping_target_group_id"].is_null(),
            "a draft has no stored identity label"
        );
    }

    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/monitoring/static-target-groups?exporter_id={exporter_id}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "list after preview: {}",
        body_text(&body)
    );
    let list_after_preview: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        list_after_preview["total"],
        serde_json::json!(1),
        "preview must not persist the draft"
    );

    // Full replacement: the old target list disappears entirely.
    let update_payload = serde_json::json!({
        "name": "Edge gateways v2",
        "slug": slug,
        "exporter_id": exporter_id,
        "scheme": "http",
        "default_port": 9100,
        "labels": {"cluster": "edge"},
        "targets": [{"address": "10.20.0.30"}]
    });
    let (status, body) = send_group(
        &app,
        "PUT",
        &format!("/api/v1/monitoring/static-target-groups/{group_id}"),
        &cookie,
        &update_payload,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "update: {}", body_text(&body));
    let updated: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        updated["group"]["name"],
        serde_json::json!("Edge gateways v2")
    );
    assert_eq!(updated["group"]["job"], serde_json::Value::Null);
    let updated_targets = updated["targets"].as_array().ok_or("updated targets")?;
    assert_eq!(updated_targets.len(), 1);
    assert_eq!(
        updated_targets[0]["address"],
        serde_json::json!("10.20.0.30")
    );

    let (status, body) = request(
        &app,
        "DELETE",
        &format!("/api/v1/monitoring/static-target-groups/{group_id}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "delete: {}",
        body_text(&body)
    );

    let (status, _) = request(
        &app,
        "GET",
        &format!("/api/v1/monitoring/static-target-groups/{group_id}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// Duplicate, malformed and oversized target lists are rejected before any row
/// is written.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn static_target_group_rejects_invalid_payloads()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (app, cookie) = admin_router_and_cookie().await;
    let suffix = unique_suffix();
    let exporter = create_exporter(&app, &cookie, &suffix).await;
    let exporter_id = exporter["id"].as_str().ok_or("exporter id")?.to_string();

    let base = |targets: serde_json::Value| {
        serde_json::json!({
            "name": "Invalid group",
            "slug": format!("invalid-{suffix}"),
            "exporter_id": exporter_id,
            "targets": targets,
        })
    };

    let cases = [
        (
            "duplicate address",
            base(serde_json::json!([
                {"address": "10.30.0.1:80"},
                {"address": "10.30.0.1:80"}
            ])),
        ),
        (
            "scheme in address",
            base(serde_json::json!([{"address": "http://10.30.0.1:80/metrics"}])),
        ),
        (
            "path in address",
            base(serde_json::json!([{"address": "10.30.0.1/metrics"}])),
        ),
        (
            "port out of range",
            base(serde_json::json!([{"address": "10.30.0.1:70000"}])),
        ),
        (
            "zero port",
            base(serde_json::json!([{"address": "10.30.0.1:0"}])),
        ),
        (
            "unbracketed ipv6",
            base(serde_json::json!([{"address": "2001:db8::1"}])),
        ),
        ("empty target list", base(serde_json::json!([]))),
        (
            "too many targets",
            base(serde_json::Value::Array(
                (0..65)
                    .map(|index| serde_json::json!({"address": format!("10.31.0.{index}")}))
                    .collect(),
            )),
        ),
        (
            "labels are not an object",
            serde_json::json!({
                "name": "Invalid group",
                "slug": format!("invalid-{suffix}"),
                "exporter_id": exporter_id,
                "labels": ["cluster"],
                "targets": [{"address": "10.30.0.1"}],
            }),
        ),
        (
            "reserved identity label",
            base(serde_json::json!([{
                "address": "10.30.0.1",
                "labels": {"piping_host_name": "forged"}
            }])),
        ),
        (
            "default port out of range",
            serde_json::json!({
                "name": "Invalid group",
                "slug": format!("invalid-{suffix}"),
                "exporter_id": exporter_id,
                "default_port": 0,
                "targets": [{"address": "10.30.0.1"}],
            }),
        ),
    ];

    for (case, payload) in cases {
        let (status, body) = send_group(
            &app,
            "POST",
            "/api/v1/monitoring/static-target-groups",
            &cookie,
            &payload,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "case `{case}` must be rejected: {}",
            body_text(&body)
        );
        let error: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(error["code"], serde_json::json!("VALIDATION_ERROR"));
    }

    let missing_exporter = serde_json::json!({
        "name": "Unknown exporter group",
        "slug": format!("unknown-{suffix}"),
        "exporter_id": Uuid::now_v7(),
        "targets": [{"address": "10.30.0.1"}],
    });
    let (status, body) = send_group(
        &app,
        "POST",
        "/api/v1/monitoring/static-target-groups",
        &cookie,
        &missing_exporter,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unknown exporter: {}",
        body_text(&body)
    );

    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/monitoring/static-target-groups?exporter_id={exporter_id}"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "list: {}", body_text(&body));
    let list: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        list["total"],
        serde_json::json!(0),
        "rejected payloads must not create groups"
    );
    Ok(())
}

/// Eight configured endpoints render as exactly eight targets with stable
/// labels and no inventory labels, whatever the host count.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn static_target_group_renders_without_host_expansion()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut state = build_test_app_state().await?;
    Arc::make_mut(&mut state.settings).monitoring.sd_token = Some("itest-static-sd".to_string());
    let app = piping_backend::app::build_router(state);
    let cookie = login_and_get_cookie(&app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("admin login")?;

    let pool = build_test_db_pool().await?;
    let suffix = unique_suffix();
    let (first_host, _) = common::seed_device(&pool, &format!("itest-static-a-{suffix}")).await?;
    let (_second_host, _) = common::seed_device(&pool, &format!("itest-static-b-{suffix}")).await?;

    let exporter = create_exporter(&app, &cookie, &suffix).await;
    let exporter_id = exporter["id"].as_str().ok_or("exporter id")?.to_string();
    let slug = format!("external-{suffix}");
    let addresses = (1..=9)
        .map(|index| format!("10.40.0.{index}"))
        .collect::<Vec<_>>();
    let targets = addresses
        .iter()
        .enumerate()
        .map(|(index, address)| {
            if index == 8 {
                serde_json::json!({"address": address, "enabled": false})
            } else {
                serde_json::json!({"address": address})
            }
        })
        .collect::<Vec<_>>();
    let payload = serde_json::json!({
        "name": "External endpoints",
        "slug": slug,
        "exporter_id": exporter_id,
        "scheme": "http",
        "default_port": 9100,
        "job": "external-node",
        "labels": {"cluster": "edge", "component": "external"},
        "targets": targets,
    });
    let (status, body) = send_group(
        &app,
        "POST",
        "/api/v1/monitoring/static-target-groups",
        &cookie,
        &payload,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create: {}", body_text(&body));
    let created: serde_json::Value = serde_json::from_slice(&body)?;
    let group_id = created["group"]["id"]
        .as_str()
        .ok_or("group id")?
        .to_string();
    assert_eq!(
        created["targets"].as_array().map(Vec::len),
        Some(9),
        "CRUD reads keep the disabled target"
    );

    let fetch_feed = |path: String| {
        let app = app.clone();
        async move { request_with_auth(&app, "GET", &path, None, None, Some("itest-static-sd")).await }
    };

    let (status, body) = fetch_feed("/api/v1/monitoring/sd?group_by=none".to_string()).await?;
    assert_eq!(status, StatusCode::OK, "sd: {}", body_text(&body));
    let feed: Vec<serde_json::Value> = serde_json::from_slice(&body)?;
    let static_groups = feed
        .iter()
        .filter(|group| {
            group["labels"]["piping_target_source"] == serde_json::json!("static_group")
        })
        .collect::<Vec<_>>();
    assert!(
        !static_groups.is_empty(),
        "the configured external group must render"
    );
    let mut unique = static_groups
        .iter()
        .flat_map(|group| {
            group["targets"]
                .as_array()
                .map(|targets| {
                    targets
                        .iter()
                        .filter_map(|target| target.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        8,
        "two hosts must not multiply the eight configured endpoints: {unique:?}"
    );
    assert!(
        unique.iter().all(|target| target.ends_with(":9100")),
        "the group default port is appended to bare addresses: {unique:?}"
    );
    assert!(
        unique.iter().all(|target| target != "10.40.0.9:9100"),
        "the disabled endpoint is excluded from service discovery"
    );

    for group in &static_groups {
        let labels = group["labels"].as_object().ok_or("labels")?;
        assert_eq!(labels["job"], serde_json::json!("external-node"));
        assert_eq!(labels["piping_job"], serde_json::json!("external-node"));
        assert_eq!(labels["cluster"], serde_json::json!("edge"));
        assert_eq!(labels["component"], serde_json::json!("external"));
        assert_eq!(labels["__scheme__"], serde_json::json!("http"));
        assert_eq!(labels["__metrics_path__"], serde_json::json!("/metrics"));
        assert_eq!(labels["piping_target_group"], serde_json::json!(slug));
        assert_eq!(
            labels["piping_target_group_id"],
            serde_json::json!(group_id)
        );
        for forbidden in [
            "piping_target_id",
            "piping_target_kind",
            "piping_host_name",
            "piping_host_address",
        ] {
            assert!(
                !labels.contains_key(forbidden),
                "static targets must not carry `{forbidden}`"
            );
        }
    }

    // Stable labels: a second render returns identical static groups.
    let (status, body) = fetch_feed("/api/v1/monitoring/sd?group_by=none".to_string()).await?;
    assert_eq!(status, StatusCode::OK, "sd repeat: {}", body_text(&body));
    let second_feed: Vec<serde_json::Value> = serde_json::from_slice(&body)?;
    let second_static_groups = second_feed
        .iter()
        .filter(|group| {
            group["labels"]["piping_target_source"] == serde_json::json!("static_group")
        })
        .cloned()
        .collect::<Vec<_>>();
    let first_static_groups = static_groups
        .iter()
        .map(|group| (*group).clone())
        .collect::<Vec<_>>();
    assert_eq!(
        second_static_groups, first_static_groups,
        "rendered static groups must be stable across requests"
    );

    // Preview shows the same group for humans.
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/monitoring/sd/preview?group_by=none",
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "preview: {}", body_text(&body));
    let preview: serde_json::Value = serde_json::from_slice(&body)?;
    let preview_groups = preview["groups"].as_array().ok_or("preview groups")?;
    assert!(
        preview_groups
            .iter()
            .any(|group| group["labels"]["piping_target_source"]
                == serde_json::json!("static_group")),
        "the SD preview renders static groups too"
    );

    // A connection target view is about that host only.
    let (status, body) = request(
        &app,
        "GET",
        &format!("/api/v1/monitoring/targets/{first_host}?group_by=none"),
        None,
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "connection target observability: {}",
        body_text(&body)
    );
    let observability: serde_json::Value = serde_json::from_slice(&body)?;
    let groups = observability["groups"]
        .as_array()
        .ok_or("observability groups")?;
    assert!(
        groups
            .iter()
            .all(|group| group["labels"]["piping_target_source"]
                != serde_json::json!("static_group")),
        "connection-target observability must not receive static groups"
    );
    Ok(())
}
