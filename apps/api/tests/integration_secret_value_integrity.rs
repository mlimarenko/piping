//! Integration tests for the accepted-secret-bytes contract.
//!
//! A secret value is stored exactly as it arrived: trimming survives nowhere,
//! because a private key needs its final newline and a password may carry
//! meaningful leading or trailing spaces. Presence stays a separate check, so a
//! genuinely empty value is still rejected.
//!
//! Requires PostgreSQL and Redis (e.g. `make run-up`). Run with:
//! `cargo test --test integration_secret_value_integrity -- --ignored`

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use axum::http::StatusCode;
use common::{request, seed_native_proxy_node, unique_suffix};
use piping_inventory_domain::secrets::application::SecretStore;
use piping_inventory_domain::secrets::infrastructure::DbSecretStore;
use serde_json::Value;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Reads back the stored value through the same store the consumers use.
async fn stored_value(
    state: &piping_backend::app::AppState,
    secret_id: Uuid,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let store = DbSecretStore::new(state.db_pool.clone());
    Ok(store
        .get_secret(secret_id)
        .await
        .map_err(|e| format!("secret store get_secret: {e}"))?)
}

/// Generates a synthetic ed25519 key in a private temporary directory. The key
/// is a native OpenSSH fixture, never a customer secret.
fn generate_synthetic_private_key(
    directory: &Path,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let path = directory.join("id_ed25519");
    let status = std::process::Command::new("ssh-keygen")
        .args([
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "synthetic-secret-integrity",
            "-f",
        ])
        .arg(&path)
        .status()?;
    assert!(
        status.success(),
        "ssh-keygen must generate the synthetic fixture key"
    );
    let key = std::fs::read_to_string(&path)?;
    assert!(
        key.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"),
        "fixture must be an OpenSSH private key block"
    );
    assert!(
        key.ends_with('\n'),
        "native ssh-keygen writes the final newline this contract protects"
    );
    Ok(key)
}

/// Runs the native OpenSSH consumer against a private key file.
fn native_parses_key(path: &Path) -> bool {
    std::process::Command::new("ssh-keygen")
        .arg("-y")
        .arg("-f")
        .arg(path)
        .output()
        .is_ok_and(|output| output.status.success())
}

fn write_private_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(contents.as_bytes())
}

fn assert_same_secret(expected: &str, stored: &str, what: &str) {
    assert_eq!(
        expected.len(),
        stored.len(),
        "{what}: stored value length {} differs from accepted length {}",
        stored.len(),
        expected.len()
    );
    assert!(
        expected == stored,
        "{what}: stored value differs from the accepted value at the same length"
    );
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_secret_value_integrity -- --ignored
async fn managed_secret_field_preserves_key_bytes_for_native_ssh_consumer() -> TestResult {
    let harness = isolated_app::harness("pip637_value_key", 0).await?;
    let result: TestResult = async {
        let state = &harness.state;
        let app = &harness.app;
        let cookie = harness.cookie.as_str();

        let consumer_id = Uuid::now_v7();
        seed_native_proxy_node(&state.db_pool, consumer_id).await;

        let private = tempfile::tempdir()?;
        let key = generate_synthetic_private_key(private.path())?;
        assert!(
            native_parses_key(&private.path().join("id_ed25519")),
            "the fixture key itself must parse before it is stored"
        );

        let payload = serde_json::json!({
            "consumer_type": "proxy_node:credential",
            "consumer_id": consumer_id,
            "owner_scope_type": "proxy_node",
            "owner_scope_id": consumer_id,
            "field_key": "piping.connections.ssh.0.private_key",
            "intent": "set",
            "value": key,
        })
        .to_string();
        let (status, body) = request(
            app,
            "PUT",
            "/api/v1/secret-fields",
            Some(&payload),
            Some(cookie),
        )
        .await
        .expect("apply set intent");
        assert_eq!(status, StatusCode::OK, "set intent must be accepted");
        let response: Value = serde_json::from_slice(&body).expect("set response json");
        let secret_id = response
            .get("secret_id")
            .and_then(Value::as_str)
            .expect("secret id");
        let secret_id = Uuid::parse_str(secret_id).expect("secret UUID");

        let stored = stored_value(state, secret_id).await?;
        assert_same_secret(&key, &stored, "managed secret field");

        let consumed = private.path().join("consumed.key");
        write_private_file(&consumed, &stored)?;
        assert!(
            native_parses_key(&consumed),
            "native OpenSSH must parse the stored key: ssh-keygen -y exit was non-zero"
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    result
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_secret_value_integrity -- --ignored
async fn managed_secret_field_preserves_meaningful_space_password() -> TestResult {
    let harness = isolated_app::harness("pip637_value_space", 1).await?;
    let result: TestResult = async {
        let state = &harness.state;
        let app = &harness.app;
        let cookie = harness.cookie.as_str();

        let consumer_id = Uuid::now_v7();
        seed_native_proxy_node(&state.db_pool, consumer_id).await;

        let password = format!("  meaningful {} tail  ", unique_suffix());
        let payload = serde_json::json!({
            "consumer_type": "proxy_node:credential",
            "consumer_id": consumer_id,
            "owner_scope_type": "proxy_node",
            "owner_scope_id": consumer_id,
            "field_key": "piping.connections.ssh.0.password",
            "intent": "set",
            "value": password,
        })
        .to_string();
        let (status, body) = request(
            app,
            "PUT",
            "/api/v1/secret-fields",
            Some(&payload),
            Some(cookie),
        )
        .await
        .expect("apply set intent");
        assert_eq!(status, StatusCode::OK, "set intent must be accepted");
        let response: Value = serde_json::from_slice(&body).expect("set response json");
        let secret_id = response
            .get("secret_id")
            .and_then(Value::as_str)
            .expect("secret id");
        let secret_id = Uuid::parse_str(secret_id).expect("secret UUID");

        let stored = stored_value(state, secret_id).await?;
        assert_same_secret(&password, &stored, "space-carrying password");
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    result
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_secret_value_integrity -- --ignored
async fn managed_secret_field_rejects_absent_value() -> TestResult {
    let harness = isolated_app::harness("pip637_value_absent", 2).await?;
    let result: TestResult = async {
        let state = &harness.state;
        let app = &harness.app;
        let cookie = harness.cookie.as_str();

        let consumer_id = Uuid::now_v7();
        seed_native_proxy_node(&state.db_pool, consumer_id).await;

        for value in ["", "   \n\t "] {
            let payload = serde_json::json!({
                "consumer_type": "proxy_node:credential",
                "consumer_id": consumer_id,
                "owner_scope_type": "proxy_node",
                "owner_scope_id": consumer_id,
                "field_key": "piping.connections.ssh.0.password",
                "intent": "set",
                "value": value,
            })
            .to_string();
            let (status, _) = request(
                app,
                "PUT",
                "/api/v1/secret-fields",
                Some(&payload),
                Some(cookie),
            )
            .await
            .expect("apply set intent");
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "an absent secret value must stay rejected"
            );
        }
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    result
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_secret_value_integrity -- --ignored
async fn named_secret_value_route_preserves_exact_bytes() -> TestResult {
    let harness = isolated_app::harness("pip637_value_named", 3).await?;
    let result: TestResult = async {
        let state = &harness.state;
        let app = &harness.app;
        let cookie = harness.cookie.as_str();

        let key = format!("pip602-integrity-{}", unique_suffix());
        let create = serde_json::json!({ "key": key, "description": null }).to_string();
        let (status, body) = request(
            app,
            "POST",
            "/api/v1/automation-secrets",
            Some(&create),
            Some(cookie),
        )
        .await
        .expect("create named secret");
        assert_eq!(status, StatusCode::CREATED, "named secret must be created");
        let created: Value = serde_json::from_slice(&body).expect("created json");
        let secret_id = created
            .get("id")
            .and_then(Value::as_str)
            .expect("named secret id")
            .to_owned();

        let private = tempfile::tempdir()?;
        let value = generate_synthetic_private_key(private.path())?;
        let set_value = serde_json::json!({ "value": value }).to_string();
        let (status, _) = request(
            app,
            "PUT",
            &format!("/api/v1/secrets/{secret_id}/value"),
            Some(&set_value),
            Some(cookie),
        )
        .await
        .expect("set named secret value");
        assert_eq!(status, StatusCode::NO_CONTENT, "value must be accepted");

        let secret_id = Uuid::parse_str(&secret_id).expect("secret UUID");
        let stored = stored_value(state, secret_id).await?;
        assert_same_secret(&value, &stored, "named secret value");

        let empty = serde_json::json!({ "value": "  \n " }).to_string();
        let (status, _) = request(
            app,
            "PUT",
            &format!("/api/v1/secrets/{secret_id}/value"),
            Some(&empty),
            Some(cookie),
        )
        .await
        .expect("set absent value");
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "an absent named secret value must stay rejected"
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    result
}
