//! PIP-368: a job token authenticated before a writer lock wait is revalidated
//! on the writer's own connection before the Inventory mutation is authorized.
//!
//! Each case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`). The job
//! token is minted by the production service against a user-owned running
//! sandbox run; no test invents a user identity for the credential.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;
#[path = "common/project_workspace.rs"]
mod project_workspace;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::unique_suffix;
use piping_backend::contexts::playbooks::application::CreateJobTokenInput;
use piping_backend::contexts::playbooks::domain::{InventorySelection, JobTokenAudience};
use serde_json::json;
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct RunningJob {
    raw_token: String,
    token_id: Uuid,
    run_id: Uuid,
}

/// Seed a user-owned running sandbox run and mint the token through the
/// production service. The owner is the fixture admin resolved from
/// `identity_user`; the token metadata is derived by the service/repository.
async fn seed_running_job(harness: &isolated_app::Harness) -> TestResult<RunningJob> {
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
    let group = Uuid::now_v7();
    let run = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO playbook_run_group(id,template_id,launch_spec,trigger_kind,status,\
         total_runs,requested_by_user_id) \
         SELECT $1,$2,$3,'manual','running',1,id \
         FROM identity_user WHERE username = $4",
    )
    .bind(group)
    .bind(workspace.template.id)
    .bind(serde_json::to_value(workspace.launch_spec(Vec::new()))?)
    .bind(common::TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO playbook_run(id,run_group_id,hostname,target_kind,target_id,\
         source_kind,source_id,status,started_at) \
         VALUES ($1,$2,'pip368-job-fixture','connection_target',$3,'device',$4,'running',now())",
    )
    .bind(run)
    .bind(group)
    .bind(Uuid::now_v7())
    .bind(Uuid::now_v7())
    .execute(pool)
    .await?;
    let issued = harness
        .state
        .services
        .playbooks
        .create_job_token(
            CreateJobTokenInput {
                run_id: run,
                expires_in_seconds: Some(300),
                scopes: Some(vec![
                    "inventory:read".to_owned(),
                    "inventory:create".to_owned(),
                ]),
                audience: JobTokenAudience::Sandbox,
                metadata: None,
            },
            chrono::Utc::now(),
        )
        .await
        .map_err(|error| format!("issue job token: {error}"))?;
    Ok(RunningJob {
        raw_token: issued.raw_token,
        token_id: issued.token.id,
        run_id: run,
    })
}

async fn site_count(harness: &isolated_app::Harness, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM dcim_site WHERE name = $1")
            .bind(name)
            .fetch_one(&harness.state.db_pool)
            .await?,
    )
}

/// Wait until a backend is blocked on the held hardware-graph advisory lock.
async fn wait_for_graph_wait(
    holder: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    holder_pid: i32,
) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(&mut **holder)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn live_job_token_can_create_a_site() -> TestResult {
    let harness = isolated_app::harness("pip368_job_recheck", 14).await?;
    let job = seed_running_job(&harness).await?;
    let name = format!("job-live-{}", unique_suffix());
    let payload = json!({"name": name.clone()}).to_string();
    let (status, bytes) = common::request_with_auth(
        &harness.app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&payload),
        None,
        Some(&job.raw_token),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(site_count(&harness, &name).await?, 1);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum WaitingChange {
    RevokeToken,
    FinishRun,
    NarrowScope,
}

/// Hold the hardware graph lock, start a job-token Site create, wait for the
/// actual advisory-lock block, then change the token/run and release.
async fn assert_waiting_job_write_rechecks(change: WaitingChange) -> TestResult {
    let harness = isolated_app::harness("pip368_job_recheck", 14).await?;
    let job = seed_running_job(&harness).await?;
    let mut holder = harness.state.db_pool.begin().await?;
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut *holder)
        .await?;
    let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *holder)
        .await?;

    let name = format!("job-wait-{}", unique_suffix());
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/inventory/sites")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", job.raw_token))
        .body(Body::from(json!({"name": name.clone()}).to_string()))?;
    let app: Router = harness.app.clone();
    let writer = tokio::spawn(async move { app.oneshot(request).await });
    wait_for_graph_wait(&mut holder, holder_pid).await?;

    let affected = match change {
        WaitingChange::RevokeToken => sqlx::query(
            "UPDATE playbook_job_token SET status = 'revoked', revoked_at = now() WHERE id = $1",
        )
        .bind(job.token_id)
        .execute(&mut *holder)
        .await?
        .rows_affected(),
        WaitingChange::FinishRun => sqlx::query(
            "UPDATE playbook_run SET status = 'succeeded', finished_at = now() WHERE id = $1",
        )
        .bind(job.run_id)
        .execute(&mut *holder)
        .await?
        .rows_affected(),
        WaitingChange::NarrowScope => {
            sqlx::query("UPDATE playbook_job_token SET scopes = $2::jsonb WHERE id = $1")
                .bind(job.token_id)
                .bind(json!(["inventory:read"]))
                .execute(&mut *holder)
                .await?
                .rows_affected()
        }
    };
    assert_eq!(affected, 1, "job authority change for {change:?}");
    holder.commit().await?;

    let response = tokio::time::timeout(Duration::from_secs(20), writer).await???;
    let expected = match change {
        WaitingChange::NarrowScope => StatusCode::FORBIDDEN,
        WaitingChange::RevokeToken | WaitingChange::FinishRun => StatusCode::UNAUTHORIZED,
    };
    assert_eq!(
        response.status(),
        expected,
        "locked job recheck for {change:?}"
    );
    assert_eq!(
        site_count(&harness, &name).await?,
        0,
        "denied job write persisted a row for {change:?}"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn waiting_job_write_rechecks_revoked_token() -> TestResult {
    assert_waiting_job_write_rechecks(WaitingChange::RevokeToken).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn waiting_job_write_rechecks_finished_run() -> TestResult {
    assert_waiting_job_write_rechecks(WaitingChange::FinishRun).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn waiting_job_write_rechecks_current_narrowed_scope() -> TestResult {
    assert_waiting_job_write_rechecks(WaitingChange::NarrowScope).await
}
