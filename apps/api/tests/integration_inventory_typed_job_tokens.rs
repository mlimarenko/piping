mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;
#[path = "common/project_workspace.rs"]
mod project_workspace;

use axum::http::StatusCode;
use piping_backend::contexts::playbooks::application::CreateJobTokenInput;
use piping_backend::contexts::playbooks::domain::InventorySelection;
use piping_backend::contexts::playbooks::domain::JobTokenAudience;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn typed_site_job_scope_revoke_and_ownerless_principal_rejection() -> TestResult {
    let harness = isolated_app::harness("pip367_job_read", 13).await?;
    let pool = &harness.state.db_pool;
    let workspace = project_workspace::seed_workspace(
        pool,
        InventorySelection::Native {
            sources: vec!["inventory.yml".to_owned()],
            ssh_record_id: None,
        },
    )
    .await
    .map_err(|error| format!("seed project workspace: {error}"))?;
    let principal = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO service_principal (id, name, slug, kind) VALUES ($1, $2, $2, 'playbook')",
    )
    .bind(principal)
    .bind(format!("typed-inventory-job-{principal}"))
    .execute(pool)
    .await?;
    for service_principal in [None, Some(principal)] {
        let group = Uuid::now_v7();
        let run = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO playbook_run_group(id,template_id,launch_spec,trigger_kind,status,\
             total_runs,requested_by_user_id,service_principal_id) \
             SELECT $1,$2,$3,'manual','running',1,CASE WHEN $4::uuid IS NULL THEN id ELSE NULL END,$4 \
             FROM identity_user WHERE username = $5",
        )
        .bind(group)
        .bind(workspace.template.id)
        .bind(serde_json::to_value(workspace.launch_spec(Vec::new()))?)
        .bind(service_principal)
        .bind(common::TEST_ADMIN_USERNAME)
        .execute(pool)
        .await?;
        sqlx::query(
            "INSERT INTO playbook_run(id,run_group_id,hostname,target_kind,target_id,\
             source_kind,source_id,status,started_at) \
             VALUES ($1,$2,'typed-inventory-fixture','connection_target',$3,'device',$4,'running',now())",
        )
        .bind(run)
        .bind(group)
        .bind(Uuid::now_v7())
        .bind(Uuid::now_v7())
        .execute(pool)
        .await?;
        for scope in ["inventory:read", "inventory:create"] {
            let issued = harness
                .state
                .services
                .playbooks
                .create_job_token(
                    CreateJobTokenInput {
                        run_id: run,
                        expires_in_seconds: Some(120),
                        scopes: Some(vec![scope.to_owned()]),
                        audience: JobTokenAudience::Sandbox,
                        metadata: None,
                    },
                    chrono::Utc::now(),
                )
                .await
                .map_err(|error| format!("issue job token for scope {scope}: {error}"))?;
            let (status, _) = common::request_with_auth(
                &harness.app,
                "GET",
                "/api/v1/inventory/sites?limit=1",
                None,
                None,
                Some(&issued.raw_token),
            )
            .await?;
            assert_eq!(
                status,
                if service_principal.is_some() {
                    StatusCode::UNAUTHORIZED
                } else if scope == "inventory:read" {
                    StatusCode::OK
                } else {
                    StatusCode::FORBIDDEN
                },
                "typed read must enforce the production job scope and active owner, principal={service_principal:?}"
            );
            sqlx::query("UPDATE playbook_job_token SET status = 'revoked' WHERE id = $1")
                .bind(issued.token.id)
                .execute(pool)
                .await?;
            let (status, _) = common::request_with_auth(
                &harness.app,
                "GET",
                "/api/v1/inventory/sites?limit=1",
                None,
                None,
                Some(&issued.raw_token),
            )
            .await?;
            assert_eq!(
                status,
                StatusCode::UNAUTHORIZED,
                "a revoked job token must not read inventory"
            );
        }
    }
    isolated_app::shutdown(harness).await?;
    Ok(())
}
