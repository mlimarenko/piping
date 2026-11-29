//! Integration tests for standardized sync mapping configuration listing.
//!
//! Requires PostgreSQL and Redis (e.g. `make run-up`). Run with:
//! `cargo test --test integration_sync_mapping_configurations -- --ignored`

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::sync::Arc;

use axum::{
    Extension,
    body::to_bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use piping_backend::api::middleware::auth::AuthContext;
use piping_backend::api::middleware::request_id::RequestId;
use piping_backend::api::rest::envelope_extractors::{Query, RequireAuthenticated};
use piping_backend::api::rest::routes::mapping_specs::{
    ListSyncMappingConfigurationsQuery, list_sync_mapping_configurations,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::shared::list_query::SortSpec;
use piping_inventory_domain::shared::request_context::{RequestAuth, RequestContext};
use piping_backend::contexts::sync::infrastructure::persistence::MappingConfigurationRepository;
use piping_backend::contexts::sync::infrastructure::persistence::repositories::MappingConfigurationListFilters;
use piping_backend::contexts::sync::infrastructure::persistence::repositories::mapping_configuration_repository::MappingConfigurationScope;
use piping_backend::contexts::sync::{
    domain::{Provider, ProviderType},
    infrastructure::persistence::ProviderRepository,
};

use common::{
    TEST_ADMIN_USERNAME, TEST_PROVIDER_ID, build_test_db_pool, build_test_redis, ensure_test_admin,
    ensure_test_provider, ensure_test_secret,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn selective_mapping_responses_check_source_before_pagination() -> TestResult {
    let harness = isolated_app::harness("pip486_selector_visibility", 15).await?;
    let result = assert_selector_visibility(&harness).await;
    let cleanup = isolated_app::shutdown(harness).await;
    result?;
    cleanup
}

async fn assert_selector_visibility(harness: &isolated_app::Harness) -> TestResult {
    let pool = &harness.state.db_pool;
    let allowed_source = Uuid::now_v7();
    let hidden_domain = Uuid::now_v7();
    let hidden_source = Uuid::now_v7();
    for (id, domain_id) in [
        (allowed_source, allowed_source),
        (hidden_domain, hidden_domain),
        (hidden_source, hidden_domain),
    ] {
        harness
            .state
            .repositories
            .sync_providers
            .create(Provider {
                id,
                domain_id,
                name: format!("fixture-{id}"),
                provider_type: ProviderType::Netbox,
                config: json!({}),
                is_enabled: false,
            })
            .await?;
    }

    let allowed_rule = Uuid::now_v7();
    let hidden_rule = Uuid::now_v7();
    let source_kind = "virtualization.virtual-machines";
    for (source, rule, name, external_id) in [
        (hidden_source, hidden_rule, "PIP486 A", "hidden-external-id"),
        (
            allowed_source,
            allowed_rule,
            "PIP486 Z",
            "allowed-external-id",
        ),
    ] {
        sqlx::query(
            "INSERT INTO mapping_configurations \
                  (logical_id,version_id,name,source_provider_id,status,direction,conflict_mode,selection) \
             VALUES ($1,1,$2,$3,'active','pull','source_wins',$4)",
        )
        .bind(rule)
        .bind(name)
        .bind(source)
        .bind(json!({"filters": { (source_kind): {"include_ids": [external_id]} }}))
        .execute(pool)
        .await?;
    }

    let list = "/api/v1/sync/mapping-configurations?search=PIP486&sort=name&limit=1";
    let allowed_detail = format!("/api/v1/sync/mapping-configurations/{allowed_rule}:1");
    let hidden_detail = format!("/api/v1/sync/mapping-configurations/{hidden_rule}:1");
    let allowed_by_provider =
        format!("/api/v1/providers/{allowed_source}/mapping-configurations/{allowed_rule}/1");
    let hidden_under_allowed_path =
        format!("/api/v1/providers/{allowed_source}/mapping-configurations/{hidden_rule}/1");
    let allowed_under_wrong_path =
        format!("/api/v1/providers/{hidden_source}/mapping-configurations/{allowed_rule}/1");
    let selector_ids =
        |body: &Value| body["selection"]["filters"][source_kind]["include_ids"].clone();

    for (index, grants) in [
        vec![
            json!({"effect":"allow","actions":["READ","EXECUTE","UPDATE"],"resources":["inventory:*"]}),
            json!({
                "effect":"deny","actions":["READ"],"resources":[format!("inventory:source:{hidden_source}")],
                "constraints":{"sync_domain_id":hidden_domain}
            }),
        ],
        vec![json!({
            "effect":"allow","actions":["READ"],"resources":[format!("inventory:source:{allowed_source}")]
        })],
    ].into_iter().enumerate() {
        let user = Uuid::now_v7();
        let username = format!("pip486-reader-{index}");
        sqlx::query(
            "INSERT INTO identity_user (id,username,email,status,auth_source) \
             VALUES($1,$2,$3,'active','local')",
        )
        .bind(user).bind(&username).bind(format!("{username}@test.local")).execute(pool).await?;
        sqlx::query(
            "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
             SELECT $1,c.password_hash,now() FROM auth_user_credential c \
             JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
        )
        .bind(user).bind(TEST_ADMIN_USERNAME).execute(pool).await?;

        for (grant_index, mut grant) in grants.into_iter().enumerate() {
            grant["name"] = json!(format!("PIP486 reader {index} policy {grant_index}"));
            grant["resource_types"] = json!(["inventory"]);
            grant["subjects"] = json!([format!("user:{user}")]);
            grant["enabled"] = json!(true);
            let payload = grant.to_string();
            let (status, body) = common::request_with_auth(
                &harness.app, "POST", "/api/v1/admin/access-control/policies",
                Some(payload.as_str()), Some(harness.cookie.as_str()), None,
            ).await?;
            assert!(status.is_success(), "{status}: {}", String::from_utf8_lossy(&body));
        }
        let cookie = common::login_and_get_cookie(
            &harness.app, &username, common::TEST_ADMIN_PASSWORD,
        ).await.ok_or("fixture reader login failed")?;

        let get = |path: &str| {
            // The request owns its URI for the future.
            let path = path.to_owned();
            let cookie = cookie.as_str();
            async move {
                common::request_with_auth(&harness.app, "GET", &path, None, Some(cookie), None).await
            }
        };
        let (status, body) = get(list).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let page: Value = serde_json::from_slice(&body)?;
        assert_eq!(page["total"], 1);
        assert_eq!(page["items"].as_array().map(Vec::len), Some(1));
        assert_eq!(page["items"][0]["logical_id"], json!(allowed_rule));
        assert_eq!(selector_ids(&page["items"][0]), json!(["allowed-external-id"]));
        for (path, expected) in [
            (allowed_detail.as_str(), StatusCode::OK),
            (allowed_by_provider.as_str(), StatusCode::OK),
            (hidden_detail.as_str(), StatusCode::NOT_FOUND),
            (hidden_under_allowed_path.as_str(), StatusCode::NOT_FOUND),
            (allowed_under_wrong_path.as_str(), StatusCode::NOT_FOUND),
        ] {
            let (status, body) = get(path).await?;
            assert_eq!(status, expected, "{path}: {}", String::from_utf8_lossy(&body));
            if status == StatusCode::OK {
                assert_eq!(selector_ids(&serde_json::from_slice(&body)?), json!(["allowed-external-id"]));
            } else {
                assert!(!String::from_utf8_lossy(&body).contains("hidden-external-id"));
            }
        }
        for (source, expected) in [(allowed_source, 1), (hidden_source, 0)] {
            let (status, body) = get(&format!("/api/v1/providers/{source}/mapping-configurations")).await?;
            assert_eq!(status, StatusCode::OK);
            let page: Value = serde_json::from_slice(&body)?;
            assert_eq!(page["items"].as_array().map(Vec::len), Some(expected));
            if expected == 1 {
                assert_eq!(selector_ids(&page["items"][0]), json!(["allowed-external-id"]));
            }
        }

        if index == 0 {
            let (status, body) = common::request_with_auth(
                &harness.app, "PATCH", &hidden_detail, Some(r#"{"name":"not visible"}"#), Some(cookie.as_str()), None,
            ).await?;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!(!String::from_utf8_lossy(&body).contains("hidden-external-id"));

            let (status, body) = get(&format!("/api/v1/providers/{hidden_source}/sample-record?model={source_kind}")).await?;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert!(!String::from_utf8_lossy(&body).contains("hidden-external-id"));
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore] // Requires PostgreSQL and Redis; run with: cargo test --test integration_sync_mapping_configurations -- --ignored
async fn sync_mapping_list_honors_logical_id_sort_filter_and_rejects_bad_sort()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let state = build_test_state_without_migrations()
        .await
        .expect("build app state");
    seed_mapping_configuration_rows(&state.db_pool)
        .await
        .expect("seed mapping configurations");
    let provider_id = Uuid::parse_str(TEST_PROVIDER_ID).expect("provider uuid");

    let rows = state
        .repositories
        .sync_mapping_configurations
        .list_for_provider_logical_id(
            MappingConfigurationScope {
                provider_id: Some(provider_id),
                logical_id: Some(logical_a()?),
                ..Default::default()
            },
            &MappingConfigurationListFilters::default(),
            Some(&SortSpec {
                key: "versions".to_string(),
                descending: false,
            }),
            20,
            0,
        )
        .await
        .expect("repository list_for_provider_logical_id");
    assert_eq!(rows.len(), 2);

    let total = state
        .repositories
        .sync_mapping_configurations
        .count_for_provider_logical_id(
            provider_id,
            logical_a()?,
            &MappingConfigurationListFilters::default(),
        )
        .await
        .expect("repository count_for_provider_logical_id");
    assert_eq!(total, 2);

    state
        .repositories
        .sync_mapping_configurations
        .get_document(logical_a()?, 1)
        .await
        .expect("repository get_document");
    state
        .repositories
        .sync_mapping_configurations
        .list_versions_for_logical_id(logical_a()?)
        .await
        .expect("repository list_versions_for_logical_id");

    let auth = build_test_auth_context(&state.db_pool).await?;
    let request_context = RequestContext::new(
        auth.user_id,
        auth.auth_method.clone(),
        None,
        "test-sync-mapping-configurations".to_string(),
        RequestAuth {
            oidc_groups: auth.oidc_groups.clone(),
            api_token_scopes: auth.api_token_scopes.clone(),
            api_token_scope_resource_override: auth.api_token_scope_resource_override.clone(),
        },
    );
    state
        .services
        .policy_evaluation
        .ensure_access(
            &request_context,
            Action::Read,
            ResourceType::Inventory,
            None,
        )
        .await
        .expect("policy evaluation should allow sync mapping list");
    for row in &rows {
        let document = state
            .repositories
            .sync_mapping_configurations
            .get_document(row.logical_id, row.version_id)
            .await
            .expect("repository get_document during handler loop")
            .expect("handler loop document exists");
        let versions = state
            .repositories
            .sync_mapping_configurations
            .list_versions_for_logical_id(row.logical_id)
            .await
            .expect("repository list_versions during handler loop");
        let is_latest = versions
            .iter()
            .map(|configuration| configuration.version_id)
            .max()
            .map(|latest| latest == row.version_id)
            .unwrap_or(false);
        assert_eq!(document.reference.version_id, row.version_id);
        assert_eq!(document.reference.logical_id, row.logical_id);
        assert_eq!(
            is_latest,
            row.version_id
                == rows
                    .iter()
                    .filter(|candidate| candidate.logical_id == row.logical_id)
                    .map(|candidate| candidate.version_id)
                    .max()
                    .unwrap_or(row.version_id)
        );
    }

    let auth_context = Extension(auth);

    let asc = get_json(
        &state,
        auth_context.clone(),
        ListSyncMappingConfigurationsQuery {
            provider_id: Some(TEST_PROVIDER_ID.to_string()),
            logical_id: Some(logical_a()?.to_string()),
            search: None,
            direction: None,
            sort: Some("versions".to_string()),
            order: Some("asc".to_string()),
            limit: 20,
            offset: 0,
        },
    )
    .await?;
    let desc = get_json(
        &state,
        auth_context.clone(),
        ListSyncMappingConfigurationsQuery {
            provider_id: Some(TEST_PROVIDER_ID.to_string()),
            logical_id: Some(logical_a()?.to_string()),
            search: None,
            direction: None,
            sort: Some("versions".to_string()),
            order: Some("desc".to_string()),
            limit: 20,
            offset: 0,
        },
    )
    .await?;
    let pull = get_json(
        &state,
        auth_context.clone(),
        ListSyncMappingConfigurationsQuery {
            provider_id: Some(TEST_PROVIDER_ID.to_string()),
            logical_id: Some(logical_a()?.to_string()),
            search: None,
            direction: Some("pull".to_string()),
            sort: None,
            order: None,
            limit: 20,
            offset: 0,
        },
    )
    .await?;
    let push = get_json(
        &state,
        auth_context.clone(),
        ListSyncMappingConfigurationsQuery {
            provider_id: Some(TEST_PROVIDER_ID.to_string()),
            logical_id: Some(logical_a()?.to_string()),
            search: None,
            direction: Some("push".to_string()),
            sort: None,
            order: None,
            limit: 20,
            offset: 0,
        },
    )
    .await?;

    assert_eq!(extract_versions(&asc), vec![1, 2]);
    assert_eq!(extract_versions(&desc), vec![2, 1]);
    assert_eq!(asc.get("total").and_then(Value::as_u64), Some(2));
    assert_eq!(desc.get("total").and_then(Value::as_u64), Some(2));
    assert_eq!(pull.get("total").and_then(Value::as_u64), Some(1));
    assert_eq!(push.get("total").and_then(Value::as_u64), Some(1));
    assert_eq!(extract_versions(&pull), vec![1]);
    assert_eq!(extract_versions(&push), vec![2]);

    let (status, body) = invoke_list(
        &state,
        auth_context,
        ListSyncMappingConfigurationsQuery {
            provider_id: Some(TEST_PROVIDER_ID.to_string()),
            logical_id: Some(logical_a()?.to_string()),
            search: None,
            direction: None,
            sort: Some("__bad__".to_string()),
            order: Some("asc".to_string()),
            limit: 20,
            offset: 0,
        },
    )
    .await
    .expect("bad sort request");
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let payload: Value = serde_json::from_slice(&body).expect("bad sort json");
    assert_eq!(
        payload.get("message").and_then(Value::as_str),
        Some("Invalid sort key \"__bad__\"")
    );
    use piping_backend::contexts::sync::domain::AbsencePolicy;
    let repo = &state.repositories.sync_mapping_configurations;
    let first = repo.get(logical_a()?, 1).await?.expect("first version");
    assert_eq!(first.absence_policy, AbsencePolicy::RetainAndReport);
    let mut next = first.clone();
    next.version_id = 3;
    next.absence_policy = AbsencePolicy::DeleteSourceOwned;
    repo.insert_new_version(&next, &[], &[]).await?;
    let stored = repo
        .get_document(logical_a()?, 3)
        .await?
        .expect("new version");
    assert_eq!(stored.absence_policy, AbsencePolicy::DeleteSourceOwned);
    assert_eq!(
        repo.get_document(logical_a()?, 1)
            .await?
            .expect("old version")
            .absence_policy,
        AbsencePolicy::RetainAndReport
    );
    let mut clone = next.clone();
    clone.version_id = 4;
    repo.insert_new_version(&clone, &[], &[]).await?;
    assert_eq!(
        repo.get(logical_a()?, 4)
            .await?
            .expect("cloned version")
            .absence_policy,
        AbsencePolicy::DeleteSourceOwned
    );
    Ok(())
}

async fn get_json(
    state: &piping_backend::app::AppState,
    auth_context: Extension<AuthContext>,
    query: ListSyncMappingConfigurationsQuery,
) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let (status, body) = invoke_list(state, auth_context, query)
        .await
        .map_err(|e| format!("request: {e}"))?;
    let body_text = String::from_utf8_lossy(&body);
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected status for sync mapping list: {body_text}"
    );
    Ok(serde_json::from_slice(&body).map_err(|e| format!("json body: {e}"))?)
}

async fn invoke_list(
    state: &piping_backend::app::AppState,
    auth_context: Extension<AuthContext>,
    query: ListSyncMappingConfigurationsQuery,
) -> Result<(StatusCode, Vec<u8>), Box<dyn std::error::Error + Send + Sync>> {
    let response = list_sync_mapping_configurations(
        State(state.clone()),
        Extension(RequestId("test-sync-mapping-configurations".to_string())),
        RequireAuthenticated(auth_context),
        HeaderMap::new(),
        Query(query),
    )
    .await
    .into_response();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, body.to_vec()))
}

fn extract_versions(payload: &Value) -> Vec<i64> {
    payload
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("version_id").and_then(Value::as_i64))
        .collect()
}

async fn seed_mapping_configuration_rows(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let provider_id = Uuid::parse_str(TEST_PROVIDER_ID)?;
    let logical_a = logical_a()?;
    let logical_b = logical_b()?;

    sqlx::query(
        r#"
        INSERT INTO mapping_configurations (
            logical_id,
            version_id,
            name,
            description,
            source_provider_id,
            target_provider_id,
            status,
            direction,
            conflict_mode,
            created_by
        ) VALUES
            ($1, 1, 'Alpha mapping', 'smoke row v1', $3, $3, 'draft', 'pull', 'source_wins', NULL),
            ($1, 2, 'Beta mapping', 'smoke row v2', $3, $3, 'active', 'push', 'field_level', NULL),
            ($2, 1, 'Gamma mapping', 'smoke row v3', $3, $3, 'active', 'bidirectional', 'target_wins', NULL)
        "#,
    )
    .bind(logical_a)
    .bind(logical_b)
    .bind(provider_id)
    .execute(pool)
    .await?;

    Ok(())
}

fn logical_a() -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    Ok(Uuid::parse_str("11111111-1111-4111-8111-111111111111")
        .map_err(|e| format!("logical_a uuid: {e}"))?)
}

fn logical_b() -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    Ok(Uuid::parse_str("22222222-2222-4222-8222-222222222222")
        .map_err(|e| format!("logical_b uuid: {e}"))?)
}

async fn build_test_auth_context(
    pool: &PgPool,
) -> Result<AuthContext, Box<dyn std::error::Error + Send + Sync>> {
    let user_id = sqlx::query_scalar::<_, Uuid>(
        r#"
        SELECT id
        FROM identity_user
        WHERE username = $1
        "#,
    )
    .bind(TEST_ADMIN_USERNAME)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("load test admin id: {e}"))?;

    Ok(AuthContext {
        user_id: Some(user_id),
        auth_method: "session".to_string(),
        ..AuthContext::anonymous()
    })
}

async fn build_test_state_without_migrations()
-> Result<piping_backend::app::AppState, Box<dyn std::error::Error + Send + Sync>> {
    let mut settings = piping_inventory_domain::config::load_settings()?;
    if settings.database.url.trim().is_empty() {
        settings.database.url = common::database_url();
    }
    if settings.redis.url.trim().is_empty() {
        settings.redis.url = common::redis_url(None)?;
    }
    settings.secrets.cipher.key_material_ref =
        "inline:MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=".to_string();
    settings.security.allow_weak_dev_secrets = true;
    let password_pepper = settings.auth.password_pepper.clone();
    let run_mode = settings.run_mode;
    let settings = Arc::new(settings);
    settings.validate_for_mode(run_mode)?;

    let db_pool = build_test_db_pool().await?;
    ensure_identity_group_membership_schema(&db_pool).await?;
    ensure_mapping_configuration_schema(&db_pool).await?;
    sqlx::query(
        r#"
        DELETE FROM mapping_configurations
        WHERE logical_id IN ($1, $2)
        "#,
    )
    .bind(logical_a()?)
    .bind(logical_b()?)
    .execute(&db_pool)
    .await?;
    ensure_test_admin(&db_pool, &password_pepper).await?;
    ensure_test_provider(&db_pool).await?;
    ensure_test_secret(&db_pool).await?;
    let redis = build_test_redis().await?;
    let state = piping_backend::app::AppState::build(settings, db_pool, redis).await?;
    Ok(state)
}

async fn ensure_mapping_configuration_schema(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let exists: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM information_schema.tables
            WHERE table_schema = 'public' AND table_name = 'mapping_configurations'
        )
        "#,
    )
    .fetch_one(pool)
    .await?;

    if exists {
        return Ok(());
    }

    // Schema is provisioned by the consolidated baseline; apply it if a bare
    // pool slipped through without migrations.
    piping_backend::storage::database::migrations::run_migrations(pool).await?;

    Ok(())
}

async fn ensure_identity_group_membership_schema(
    pool: &PgPool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let exists: bool = sqlx::query_scalar(
        r#"
        SELECT EXISTS (
            SELECT 1
            FROM information_schema.tables
            WHERE table_schema = 'public' AND table_name = 'identity_group_membership'
        )
        "#,
    )
    .fetch_one(pool)
    .await?;

    if exists {
        return Ok(());
    }

    // Schema is provisioned by the consolidated baseline; apply it if a bare
    // pool slipped through without migrations.
    piping_backend::storage::database::migrations::run_migrations(pool).await?;

    Ok(())
}
