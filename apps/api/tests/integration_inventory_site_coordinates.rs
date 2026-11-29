//! Site coordinates keep the inclusive WGS-84 contract the inventory map uses:
//! a present latitude/longitude outside `[-90, 90]` / `[-180, 180]` is refused
//! before any row changes, while the limits, zero and nullable/absent values
//! still persist. Every case is `#[ignore]`, needs the isolated PostgreSQL and
//! Redis fixture, and assumes the documented backend suite command
//! (`--test-threads=1`).

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{request, unique_suffix};
use isolated_app::Harness;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn json_request(
    harness: &Harness,
    method: &str,
    path: &str,
    body: Value,
    cookie: Option<&str>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.to_string();
    let (status, bytes) = request(&harness.app, method, path, Some(&payload), cookie).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn site_count(harness: &Harness, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name = $1")
            .bind(name)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

/// `(latitude, longitude)` as persisted, or `None` when the row is absent.
async fn stored_coordinates(
    harness: &Harness,
    name: &str,
) -> TestResult<Option<(Option<f64>, Option<f64>)>> {
    let stored: Option<(Option<f64>, Option<f64>)> =
        sqlx::query_as("SELECT latitude::float8, longitude::float8 FROM dcim_site WHERE name = $1")
            .bind(name)
            .fetch_optional(&harness.state.db_pool)
            .await?;
    Ok(stored)
}

fn validation_message(body: &Value) -> &str {
    body["message"].as_str().unwrap_or_default()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_create_and_bulk_keep_inclusive_wgs84_coordinate_boundaries() -> TestResult {
    let harness = isolated_app::harness("pip_site_coordinates", 8).await?;
    let suffix = unique_suffix();

    // Inclusive limits and zero remain valid and persist.
    for (label, latitude, longitude) in [
        ("north-east", 90.0, 180.0),
        ("south-west", -90.0, -180.0),
        ("origin", 0.0, 0.0),
    ] {
        let name = format!("coords-{label}-{suffix}");
        let (status, body) = json_request(
            &harness,
            "POST",
            "/api/v1/inventory/sites",
            json!({"name": name, "latitude": latitude, "longitude": longitude}),
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::CREATED, "{label}: {body}");
        assert_eq!(
            stored_coordinates(&harness, &name).await?,
            Some((Some(latitude), Some(longitude))),
            "{label} coordinates must persist exactly"
        );
    }

    // An omitted pair stays valid and persists as NULL.
    let absent_name = format!("coords-absent-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": absent_name}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        stored_coordinates(&harness, &absent_name).await?,
        Some((None, None))
    );

    // Explicit nulls clear both fields, as the full-PUT/nullable contract says.
    let null_name = format!("coords-explicit-null-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": null_name, "latitude": null, "longitude": null}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        stored_coordinates(&harness, &null_name).await?,
        Some((None, None))
    );

    // Out-of-range present values are refused with the normal validation body
    // and leave no row behind.
    for (label, latitude, longitude, field) in [
        ("latitude-above", Some(90.000001), None, "latitude"),
        ("latitude-below", Some(-90.5), None, "latitude"),
        ("longitude-above", None, Some(180.000001), "longitude"),
        ("longitude-below", None, Some(-181.0), "longitude"),
    ] {
        let name = format!("coords-rejected-{label}-{suffix}");
        let (status, body) = json_request(
            &harness,
            "POST",
            "/api/v1/inventory/sites",
            json!({"name": name, "latitude": latitude, "longitude": longitude}),
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["code"], "VALIDATION_ERROR", "{label}: {body}");
        assert!(
            validation_message(&body).contains(field),
            "{label} error must name {field}: {body}"
        );
        assert_eq!(
            site_count(&harness, &name).await?,
            0,
            "{label} must not insert"
        );
    }

    // Bulk refuses only the invalid items; the valid boundaries in the same
    // batch are created.
    let bulk_ok = format!("coords-bulk-ok-{suffix}");
    let bulk_bad_latitude = format!("coords-bulk-lat-{suffix}");
    let bulk_bad_longitude = format!("coords-bulk-lon-{suffix}");
    let bulk_null = format!("coords-bulk-null-{suffix}");
    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites/bulk",
        json!({"items": [
            {"name": bulk_ok, "latitude": 90, "longitude": -180},
            {"name": bulk_bad_latitude, "latitude": 90.000001},
            {"name": bulk_bad_longitude, "longitude": 180.000001},
            {"name": bulk_null},
        ]}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["created"].as_array().ok_or("created")?.len(), 2);
    let errors = body["errors"].as_array().ok_or("errors")?;
    assert_eq!(errors.len(), 2, "{body}");
    assert_eq!(errors[0]["index"], json!(2), "{body}");
    assert!(
        errors[0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("latitude"),
        "{body}"
    );
    assert_eq!(errors[1]["index"], json!(3), "{body}");
    assert!(
        errors[1]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("longitude"),
        "{body}"
    );
    assert_eq!(
        stored_coordinates(&harness, &bulk_ok).await?,
        Some((Some(90.0), Some(-180.0)))
    );
    assert_eq!(
        stored_coordinates(&harness, &bulk_null).await?,
        Some((None, None))
    );
    assert_eq!(site_count(&harness, &bulk_bad_latitude).await?, 0);
    assert_eq!(site_count(&harness, &bulk_bad_longitude).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn site_update_refuses_out_of_range_and_keeps_the_stored_row() -> TestResult {
    let harness = isolated_app::harness("pip_site_coordinates", 8).await?;
    let suffix = unique_suffix();
    let name = format!("coords-update-{suffix}");

    let (status, body) = json_request(
        &harness,
        "POST",
        "/api/v1/inventory/sites",
        json!({"name": name, "latitude": 51.5, "longitude": -0.12}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let site_id = body["id"].as_str().ok_or("site id")?.to_owned();

    for (label, latitude, longitude, field) in [
        ("latitude-above", Some(90.000001), Some(-0.12), "latitude"),
        (
            "longitude-below",
            Some(51.5),
            Some(-180.000001),
            "longitude",
        ),
    ] {
        let (status, body) = json_request(
            &harness,
            "PUT",
            &format!("/api/v1/inventory/sites/{site_id}"),
            json!({"name": name, "latitude": latitude, "longitude": longitude}),
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["code"], "VALIDATION_ERROR", "{label}: {body}");
        assert!(
            validation_message(&body).contains(field),
            "{label} error must name {field}: {body}"
        );
        assert_eq!(
            stored_coordinates(&harness, &name).await?,
            Some((Some(51.5), Some(-0.12))),
            "{label} must leave the stored row unchanged"
        );
    }

    // Zero is a present value, not an absent one.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        json!({"name": name, "latitude": 0, "longitude": 0}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_coordinates(&harness, &name).await?,
        Some((Some(0.0), Some(0.0)))
    );

    // An omitted coordinate pair keeps the existing full-PUT contract: the
    // replacement clears it.
    let (status, body) = json_request(
        &harness,
        "PUT",
        &format!("/api/v1/inventory/sites/{site_id}"),
        json!({"name": name}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        stored_coordinates(&harness, &name).await?,
        Some((None, None))
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create an active single-step template that creates one Site from `payload`.
async fn template_with_site_step(
    harness: &Harness,
    name: &str,
    payload: Value,
) -> TestResult<String> {
    let (status, body) = json_request(
        harness,
        "POST",
        "/api/v1/inventory/templates",
        json!({
            "name": name,
            "status": "active",
            "steps": [{
                "step_key": "site",
                "resource_type": "site",
                "operation": "create",
                "payload_template": payload,
            }],
        }),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    Ok(body["id"].as_str().ok_or("template id")?.to_owned())
}

async fn run_template(harness: &Harness, template_id: &str) -> TestResult<Value> {
    let (status, body) = json_request(
        harness,
        "POST",
        &format!("/api/v1/inventory/templates/{template_id}/runs"),
        json!({"variables": {}}),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    Ok(body)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn template_site_step_refuses_out_of_range_coordinates_without_a_row() -> TestResult {
    let harness = isolated_app::harness("pip_site_coordinates", 8).await?;
    let suffix = unique_suffix();

    let rejected_name = format!("coords-template-rejected-{suffix}");
    let rejected = template_with_site_step(
        &harness,
        &format!("coords-template-rejected-{suffix}"),
        json!({"name": rejected_name, "status": "active", "latitude": 90.000001}),
    )
    .await?;
    let run = run_template(&harness, &rejected).await?;
    assert_eq!(run["summary"]["failed_steps"], json!(1), "{run}");
    assert_eq!(site_count(&harness, &rejected_name).await?, 0);

    // The same step accepts an inclusive boundary pair and persists it.
    let accepted_name = format!("coords-template-accepted-{suffix}");
    let accepted = template_with_site_step(
        &harness,
        &format!("coords-template-accepted-{suffix}"),
        json!({"name": accepted_name, "status": "active", "latitude": 90, "longitude": -180}),
    )
    .await?;
    let run = run_template(&harness, &accepted).await?;
    assert_eq!(run["summary"]["succeeded_steps"], json!(1), "{run}");
    assert_eq!(
        stored_coordinates(&harness, &accepted_name).await?,
        Some((Some(90.0), Some(-180.0)))
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
