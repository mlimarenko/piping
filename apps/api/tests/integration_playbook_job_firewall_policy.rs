//! PIP-211: a run-bound playbook job token reaches the firewall-policy endpoint
//! only for the concrete host its run is bound to, and only under the run
//! group's live initiating actor's permissions.
//!
//! The token itself carries no user identity and no permission of its own: the
//! `inventory:read` token ceiling narrows the caller, it never grants. Every
//! case below drives the real REST endpoint with a real `pjt_` bearer token.
mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;
#[path = "common/project_workspace.rs"]
mod project_workspace;

use axum::http::StatusCode;
use piping_backend::app::AppState;
use piping_backend::contexts::playbooks::application::CreateArtifactInput;
use piping_backend::contexts::playbooks::domain::{
    InventorySelection, JobTokenAudience, ResolvedTarget,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::application::mutation_context::InventoryMutationContext;
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;
use piping_inventory_domain::shared::request_context::{RequestAuth, RequestContext};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const POLICY: &str = "/api/v1/inventory/dataflows/firewall-policy";
const VM_TYPES: &str = "/api/v1/inventory/virtual-machine-types";

fn response_shape(body: &[u8]) -> String {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => {
            format!("json object keys: {:?}", object.keys().collect::<Vec<_>>())
        }
        Ok(Value::Array(array)) => format!("json array length: {}", array.len()),
        Ok(_) => "json scalar".to_string(),
        Err(_) => format!("non-json body, {} bytes", body.len()),
    }
}

async fn wait_for_gate(
    pool: &PgPool,
    gate_pid: i32,
    query_pattern: &str,
    stage: &str,
    task: &mut tokio::task::JoinHandle<TestResult<(StatusCode, Vec<u8>)>>,
) -> TestResult {
    let wait = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "WITH RECURSIVE blocked(pid) AS (SELECT $1::int UNION SELECT a.pid FROM pg_stat_activity a JOIN blocked b ON b.pid = ANY(pg_blocking_pids(a.pid))) SELECT EXISTS (SELECT 1 FROM pg_stat_activity a JOIN blocked b ON b.pid = a.pid WHERE a.pid <> $1 AND a.query LIKE $2)",
            )
            .bind(gate_pid).bind(query_pattern).fetch_one(pool).await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        result = task => {
            let (status, body) = result??;
            Err(format!("{stage}: request completed before lock boundary: status {status}, {}", response_shape(&body)).into())
        }
        result = tokio::time::timeout(std::time::Duration::from_secs(20), wait) => {
            match result {
                Ok(result) => result.map_err(Into::into),
                Err(_) => {
                    let locks: Vec<(i32, Option<String>, Option<String>, Vec<i32>)> = sqlx::query_as(
                        "SELECT pid, wait_event_type, wait_event, pg_blocking_pids(pid) FROM pg_stat_activity WHERE datname = current_database() AND (pid = $1 OR wait_event_type = 'Lock') ORDER BY pid LIMIT 20",
                    ).bind(gate_pid).fetch_all(pool).await?;
                    Err(format!("{stage}: lock boundary timed out; (pid, wait type, wait event, blockers): {locks:?}").into())
                }
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn collected_facts_and_group_callback_serialize_without_deadlock() -> TestResult {
    use piping_backend::contexts::playbooks::application::playbook_service::PlaybookRunGroupEventListFilter;
    use piping_backend::contexts::playbooks::infrastructure::persistence::{
        PlaybookRepository, SqlxPlaybookRepository,
    };
    use sha2::{Digest, Sha256};
    use std::time::Duration;

    let harness = isolated_app::harness("pip559_ingest_callback", 6).await?;
    let pool = &harness.state.db_pool;
    let (device, _) = common::seed_device(pool, "pip559-ingest-callback").await?;
    let admin: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    let run = seed_run(pool, "pip559", device, Some(admin), None).await?;
    // seed_run normally uses a distinct source; this test ingests into the device.
    sqlx::query("UPDATE playbook_run SET source_id = $2, hostname = $3 WHERE id = $1")
        .bind(run)
        .bind(device)
        .bind("  concurrent-host  ")
        .execute(pool)
        .await?;
    let group: Uuid = sqlx::query_scalar("SELECT run_group_id FROM playbook_run WHERE id = $1")
        .bind(run)
        .fetch_one(pool)
        .await?;
    let ingest_token = job_token(
        &harness.state,
        run,
        &["inventory:create", "inventory:update"],
    )
    .await?;
    let group_token_id = Uuid::now_v7();
    let secret = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());
    let group_token = format!("pjt_{group_token_id}_{secret}");
    sqlx::query("INSERT INTO playbook_run_group_callback_token (id, run_group_id, token_hash, token_prefix, status, expires_at) VALUES ($1, $2, $3, $4, 'active', now() + interval '1 hour')")
        .bind(group_token_id)
        .bind(group)
        .bind(hex::encode(Sha256::digest(group_token.as_bytes())))
        .bind(format!("pjt_{}", &secret[..8]))
        .execute(pool)
        .await?;

    let mut gate = pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT id FROM playbook_run_group WHERE id = $1 FOR UPDATE")
        .bind(group)
        .execute(&mut *gate)
        .await?;

    let ingest_body = json!({
        "run_group_id": group, "run_id": run, "connection_target_id": device,
        "inventory_kind": "device", "inventory_id": device,
        "hardware": {"serial": "pip559-serial"}
    })
    .to_string();
    let ingest_app = harness.app.clone();
    let mut ingest = tokio::spawn(async move {
        common::request_with_auth(
            &ingest_app,
            "POST",
            "/api/v1/inventory/collected-facts",
            Some(&ingest_body),
            None,
            Some(&ingest_token),
        )
        .await
    });

    // Wait for the real ingest transaction to reach its group lock, not merely
    // for a task to be scheduled. Its run row must still be freely lockable.
    wait_for_gate(
        pool,
        gate_pid,
        "SELECT id FROM playbook_run_group WHERE id = $1 FOR UPDATE",
        "ingest group lock",
        &mut ingest,
    )
    .await?;
    let mut probe = pool.begin().await?;
    sqlx::query("SELECT id FROM playbook_run WHERE id = $1 FOR UPDATE NOWAIT")
        .bind(run)
        .execute(&mut *probe)
        .await?;
    probe.rollback().await?;

    let callback_body = json!({"batch_id": Uuid::now_v7(), "events": [{
        "run_id": run, "host": "concurrent-host", "event_kind": "stdout",
        "event_type": "console_line", "message": "concurrent callback", "payload": {}
    }]})
    .to_string();
    let callback_uri = format!("/api/v1/playbooks/run-groups/{group}/events/batch");
    let callback_app = harness.app.clone();
    let mut callback = tokio::spawn(async move {
        common::request_with_auth(
            &callback_app,
            "POST",
            &callback_uri,
            Some(&callback_body),
            None,
            Some(&group_token),
        )
        .await
    });
    wait_for_gate(
        pool,
        gate_pid,
        "%FROM playbook_run_group_callback_token AS callback_token%",
        "callback group lock",
        &mut callback,
    )
    .await?;
    gate.commit().await?;

    let ((ingest_status, ingest_response), (callback_status, callback_response)) =
        tokio::time::timeout(Duration::from_secs(20), async {
            let (a, b) = tokio::join!(ingest, callback);
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>((a??, b??))
        })
        .await
        .map_err(|_| "ingest and callback completion timed out")??;
    assert_eq!(
        ingest_status,
        StatusCode::OK,
        "{}",
        response_shape(&ingest_response)
    );
    assert_eq!(
        callback_status,
        StatusCode::CREATED,
        "{}",
        response_shape(&callback_response)
    );
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device)
        .fetch_one(pool)
        .await?;
    assert_eq!(serial, "pip559-serial");
    let repo = SqlxPlaybookRepository::new(pool.clone());
    let events = repo
        .list_run_group_events(
            group,
            PlaybookRunGroupEventListFilter {
                host: Some("concurrent-host".to_string()),
                ..Default::default()
            },
            100,
            0,
        )
        .await?
        .items;
    assert_eq!(events.len(), 2);
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let receipt = events
        .iter()
        .find(|event| event.server_verified_ingest)
        .expect("verified ingest receipt");
    assert_eq!(receipt.host.as_deref(), Some("concurrent-host"));
    assert_eq!(receipt.payload["connection_target_id"], json!(device));
    assert_eq!(
        events
            .iter()
            .filter(|event| !event.server_verified_ingest && event.event_type == "console_line")
            .count(),
        1
    );
    let active: bool = sqlx::query_scalar(
        "SELECT status = 'active' AND revoked_at IS NULL FROM playbook_job_token WHERE run_id = $1",
    )
    .bind(run)
    .fetch_one(pool)
    .await?;
    assert!(active);
    let group_authority: bool = sqlx::query_scalar(
        "SELECT status = 'active' FROM playbook_run_group_callback_token WHERE id = $1",
    )
    .bind(group_token_id)
    .fetch_one(pool)
    .await?;
    assert!(group_authority);
    let sequence: i64 =
        sqlx::query_scalar("SELECT event_sequence_counter FROM playbook_run_group WHERE id = $1")
            .bind(group)
            .fetch_one(pool)
            .await?;
    assert_eq!(sequence, 2);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

struct Actor {
    id: Uuid,
    username: String,
    cookie: String,
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn timeout_reaper_skips_group_held_ahead_of_ingest() -> TestResult {
    use piping_backend::contexts::playbooks::infrastructure::persistence::{
        PlaybookRepository, SqlxPlaybookRepository, TimeoutStuckRunsRecord,
    };
    use std::time::Duration;

    let harness = isolated_app::harness("pip559_reaper_ingest", 6).await?;
    let pool = &harness.state.db_pool;
    let (device, _) = common::seed_device(pool, "pip559-reaper").await?;
    let admin: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    let run = seed_run(pool, "reaper", device, Some(admin), None).await?;
    sqlx::query("UPDATE playbook_run SET source_id = $2, started_at = now() - interval '5 minutes', timeout_seconds = 1 WHERE id = $1")
        .bind(run).bind(device).execute(pool).await?;
    let group: Uuid = sqlx::query_scalar("SELECT run_group_id FROM playbook_run WHERE id = $1")
        .bind(run)
        .fetch_one(pool)
        .await?;
    let callback_id = Uuid::now_v7();
    sqlx::query("INSERT INTO playbook_run_group_callback_token (id, run_group_id, token_hash, token_prefix, status, expires_at) VALUES ($1, $2, $3, 'pjt_fixture1', 'active', now() + interval '1 hour')")
        .bind(callback_id).bind(group).bind(format!("{0}{0}", callback_id.simple())).execute(pool).await?;
    let token = job_token(
        &harness.state,
        run,
        &["inventory:create", "inventory:update"],
    )
    .await?;
    let mut gate = pool.begin().await?;
    let gate_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *gate)
        .await?;
    sqlx::query("SELECT id FROM playbook_run_group WHERE id = $1 FOR UPDATE")
        .bind(group)
        .execute(&mut *gate)
        .await?;
    let body = json!({"run_group_id": group, "run_id": run, "connection_target_id": device,
        "inventory_kind": "device", "inventory_id": device, "hardware": {"serial": "reaper-serial"}}).to_string();
    let app = harness.app.clone();
    let mut ingest = tokio::spawn(async move {
        common::request_with_auth(
            &app,
            "POST",
            "/api/v1/inventory/collected-facts",
            Some(&body),
            None,
            Some(&token),
        )
        .await
    });
    wait_for_gate(
        pool,
        gate_pid,
        "SELECT id FROM playbook_run_group WHERE id = $1 FOR UPDATE",
        "reaper test ingest group lock",
        &mut ingest,
    )
    .await?;
    let repo = SqlxPlaybookRepository::new(pool.clone());
    let reap = TimeoutStuckRunsRecord {
        now: chrono::Utc::now(),
        limit: 10,
    };
    // The reaper must skip the locked group without first taking its run.
    let skipped = tokio::time::timeout(
        Duration::from_secs(20),
        repo.timeout_stuck_runs(reap.clone()),
    )
    .await
    .map_err(|_| "reaper did not skip locked group")??;
    assert!(skipped.runs.iter().all(|item| item.id != run));
    gate.commit().await?;
    let (status, response) = tokio::time::timeout(Duration::from_secs(20), ingest)
        .await
        .map_err(|_| "reaper test ingest completion timed out")???;
    assert_eq!(status, StatusCode::OK, "{}", response_shape(&response));
    let result = tokio::time::timeout(Duration::from_secs(20), repo.timeout_stuck_runs(reap))
        .await
        .map_err(|_| "reaper completion timed out")??;
    assert!(result.runs.iter().any(|item| item.id == run));
    let serial: String = sqlx::query_scalar("SELECT serial FROM dcim_device WHERE id = $1")
        .bind(device)
        .fetch_one(pool)
        .await?;
    assert_eq!(serial, "reaper-serial");
    let events = repo.list_run_events(run, 100, 0).await?.items;
    assert_eq!(events.len(), 2);
    assert!(events.iter().any(|event| event.server_verified_ingest));
    assert!(
        events
            .iter()
            .any(|event| event.event_type == "run_timed_out")
    );
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let (run_status, group_status, token_status, revoked): (String, String, String, bool) = sqlx::query_as("SELECT r.status, g.status, t.status, t.revoked_at IS NOT NULL FROM playbook_run r JOIN playbook_run_group g ON g.id = r.run_group_id JOIN playbook_job_token t ON t.run_id = r.id WHERE r.id = $1")
        .bind(run).fetch_one(pool).await?;
    assert_eq!(
        (
            run_status.as_str(),
            group_status.as_str(),
            token_status.as_str(),
            revoked
        ),
        ("timed_out", "timed_out", "revoked", true)
    );
    let callback_revoked: bool = sqlx::query_scalar("SELECT status = 'revoked' AND revoked_at IS NOT NULL FROM playbook_run_group_callback_token WHERE id = $1")
        .bind(callback_id).fetch_one(pool).await?;
    assert!(callback_revoked);
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn collected_facts_conflicting_prefixes_are_rejected_by_http_before_writes() -> TestResult {
    let harness = isolated_app::harness("pip552_conflicting_cidr", 6).await?;
    let state = &harness.state;
    let pool = &state.db_pool;
    let (host, _) = common::seed_device(pool, "pip552-conflicting-cidr").await?;
    let admin: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    let run = seed_run(pool, "pip552", host, Some(admin), None).await?;
    let group: Uuid = sqlx::query_scalar("SELECT run_group_id FROM playbook_run WHERE id = $1")
        .bind(run)
        .fetch_one(pool)
        .await?;
    let token = job_token(state, run, &["inventory:create", "inventory:update"]).await?;
    let existing = ip(state, admin, "10.0.0.5/24").await?;
    let initial_count: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(pool)
        .await?;
    for addresses in [
        ["10.0.0.5/24", "10.0.0.5/32"],
        ["10.0.0.5/32", "10.0.0.5/24"],
    ] {
        let payload = json!({
            "run_group_id": group, "run_id": run, "connection_target_id": host,
            "inventory_kind": "device", "inventory_id": host,
            "interfaces": [{"name": "eth0", "addresses": addresses}]
        })
        .to_string();
        let (status, body) = common::request_with_auth(
            &harness.app,
            "POST",
            "/api/v1/inventory/collected-facts",
            Some(&payload),
            None,
            Some(&token),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{}",
            String::from_utf8_lossy(&body)
        );
        let body: Value = serde_json::from_slice(&body)?;
        assert_eq!(body["code"], "VALIDATION_ERROR");
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.contains("Conflicting CIDR prefixes"))
        );
    }
    let interfaces: i64 =
        sqlx::query_scalar("SELECT count(*) FROM dcim_interface WHERE device_id = $1")
            .bind(host)
            .fetch_one(pool)
            .await?;
    let ledger: i64 = sqlx::query_scalar("SELECT count(*) FROM inventory_collected_field WHERE inventory_kind = 'device' AND inventory_id = $1")
        .bind(host).fetch_one(pool).await?;
    let row: (String, Option<Uuid>, String, String) = sqlx::query_as(
        "SELECT address::text, assigned_object_id, status, description FROM ipam_ipaddress WHERE id = $1",
    )
    .bind(existing)
    .fetch_one(pool)
    .await?;
    let address_count: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_ipaddress")
        .fetch_one(pool)
        .await?;
    let primary: Option<Uuid> =
        sqlx::query_scalar("SELECT primary_ip4_id FROM dcim_device WHERE id = $1")
            .bind(host)
            .fetch_one(pool)
            .await?;
    assert_eq!((interfaces, ledger, primary), (0, 0, None));
    assert_eq!(address_count, initial_count);
    assert_eq!(
        row,
        ("10.0.0.5/24".into(), None, "active".into(), "".into())
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn job_token_firewall_policy_is_bound_to_its_host_and_live_actor() -> TestResult {
    // The resolver rejects duplicate ownership; prior fixtures must not share IPs.
    let harness = isolated_app::harness("pip211_job_policy", 6).await?;
    let state = harness.state.clone();
    let pool: PgPool = state.db_pool.clone();
    let app = harness.app.clone();
    let admin = harness.cookie.clone();
    let admin_id: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(common::TEST_ADMIN_USERNAME)
        .fetch_one(&pool)
        .await?;

    let prefix = format!("pip211-job-policy-{}", common::unique_suffix());
    let (host, _) = common::seed_device(&pool, &prefix).await?;
    let (peer, _) = common::seed_device(&pool, &prefix).await?;
    let (site, role): (Uuid, Uuid) =
        sqlx::query_as("SELECT site_id, role_id FROM dcim_device WHERE id = $1")
            .bind(host)
            .fetch_one(&pool)
            .await?;
    let vm = Uuid::now_v7();
    seed_virtual_machine(&state, admin_id, vm, &format!("{prefix}-vm"), site, role).await?;

    // A real contributing peer: the host and the peer share an address family so
    // the policy snapshot requires both, and a peer the actor cannot see must
    // suppress the whole answer.
    let host_ip = ip(&state, admin_id, "198.51.100.10/24").await?;
    let peer_ip = ip(&state, admin_id, "198.51.100.20/24").await?;
    assign(&state, admin_id, host, &[host_ip]).await?;
    assign(&state, admin_id, peer, &[peer_ip]).await?;
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/inventory/dataflows",
        Some(
            &json!({
                "name": format!("{prefix}-flow"),
                "status": "active",
                "sources": [{"object_type": "dcim.device", "object_id": host, "address_mode": "all"}],
                "destinations": [{"object_type": "dcim.device", "object_id": peer, "address_mode": "all"}],
            })
            .to_string(),
        ),
        Some(&admin),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "active flow: {}",
        String::from_utf8_lossy(&body)
    );

    let allowed = seed_actor(&app, &pool, &prefix, "allowed", true, true, None).await?;
    let peer_denied =
        seed_actor(&app, &pool, &prefix, "peer-denied", true, true, Some(peer)).await?;
    let inventory_only =
        seed_actor(&app, &pool, &prefix, "inventory-only", true, false, None).await?;
    let target_only = seed_actor(&app, &pool, &prefix, "target-only", false, true, None).await?;

    // --- The bound device: allowed for a live, permitted initiator. ---------
    let device_run = seed_run(&pool, "device", host, Some(allowed.id), None).await?;
    let device_token = job_token(&state, device_run, &["inventory:read"]).await?;
    let (status, body) = policy(&app, Some(&device_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::OK, "bound device policy");
    assert_eq!(body["host"]["object_id"], json!(host));
    assert!(
        body["rules"]
            .as_array()
            .is_some_and(|rules| !rules.is_empty()),
        "the bound host keeps its real policy: {body}"
    );

    // --- The bound virtual machine: the same token shape, another kind. -----
    let vm_run = seed_run(&pool, "vm", vm, Some(allowed.id), None).await?;
    let vm_token = job_token(&state, vm_run, &["inventory:read"]).await?;
    let (status, body) = policy(&app, Some(&vm_token), "virtualization.virtualmachine", vm).await?;
    assert_eq!(status, StatusCode::OK, "bound virtual machine policy");
    assert_eq!(body["host"]["object_id"], json!(vm));

    // --- A device/VM id collision is ambiguous, so the token fails closed. --
    // Host UUIDs are unique per table; the token carries no device/VM kind.
    let (collision_host, _) = common::seed_device(&pool, &prefix).await?;
    seed_virtual_machine(
        &state,
        admin_id,
        collision_host,
        &format!("{prefix}-collision-vm"),
        site,
        role,
    )
    .await?;
    let collision_run =
        seed_run(&pool, "collision", collision_host, Some(allowed.id), None).await?;
    let collision_token = job_token(&state, collision_run, &["inventory:read"]).await?;
    for host_type in ["dcim.device", "virtualization.virtualmachine"] {
        let (status, _) = policy(&app, Some(&collision_token), host_type, collision_host).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "an ambiguous device/VM id must not yield a policy for {host_type}"
        );
    }

    // --- Another host, another kind of the bound id, and a non-host type. ---
    let (status, _) = policy(&app, Some(&device_token), "dcim.device", peer).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "unbound host");
    let (status, _) = policy(
        &app,
        Some(&device_token),
        "virtualization.virtualmachine",
        host,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "kind swapped on the bound id"
    );
    let (status, _) = policy(&app, Some(&device_token), "dcim.site", site).await?;
    assert_eq!(status, StatusCode::BAD_REQUEST, "non-host endpoint type");

    // Native-inventory runs may have no managed host binding. Removing a
    // previously bound target must invalidate its token rather than grant broadly.
    let unbound_run = seed_run(&pool, "unbound", host, Some(allowed.id), None).await?;
    let unbound_token = job_token(&state, unbound_run, &["inventory:read"]).await?;
    sqlx::query("UPDATE playbook_run SET target_kind = NULL, target_id = NULL WHERE id = $1")
        .bind(unbound_run)
        .execute(&pool)
        .await?;
    let (status, _) = policy(&app, Some(&unbound_token), "dcim.device", host).await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "run lost its managed-host binding"
    );

    // --- The actor's own live permissions decide, not the token ceiling. ----
    let inventory_only_run =
        seed_run(&pool, "inventory", host, Some(inventory_only.id), None).await?;
    let inventory_only_token = job_token(&state, inventory_only_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&inventory_only_token), "dcim.device", host).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an inventory-only initiator cannot read connection-target policy"
    );

    let target_only_run = seed_run(&pool, "target", host, Some(target_only.id), None).await?;
    let target_only_token = job_token(&state, target_only_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&target_only_token), "dcim.device", host).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "connection-target visibility does not replace the endpoint's inventory read"
    );

    let peer_denied_run = seed_run(&pool, "peer", host, Some(peer_denied.id), None).await?;
    let peer_denied_token = job_token(&state, peer_denied_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&peer_denied_token), "dcim.device", host).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a peer outside the actor's visibility suppresses the policy"
    );

    // --- Request-scoped conditions apply to the job's live actor. -----------
    // The token's no-identity rule never means "no IP/time context": both the
    // job-bound decision and the actor's own interactive request evaluate the
    // constraint against THIS request.
    let ip_denied = seed_actor(&app, &pool, &prefix, "ip-denied", true, true, None).await?;
    seed_constrained_policy(
        &pool,
        &prefix,
        "ip-denied",
        ip_denied.id,
        "deny",
        json!({"ip_range": "198.51.100.0/24"}),
    )
    .await?;
    let ip_granted = seed_actor(&app, &pool, &prefix, "ip-granted", true, false, None).await?;
    seed_constrained_policy(
        &pool,
        &prefix,
        "ip-granted",
        ip_granted.id,
        "allow",
        json!({"ip_range": "198.51.100.0/24"}),
    )
    .await?;
    let window_granted =
        seed_actor(&app, &pool, &prefix, "window-granted", true, false, None).await?;
    seed_constrained_policy(
        &pool,
        &prefix,
        "window-granted",
        window_granted.id,
        "allow",
        json!({"time_window": {"start": "2020-01-01T00:00:00Z", "end": "2020-01-02T00:00:00Z"}}),
    )
    .await?;
    // The actors logged in above, so their earlier policy resolution is cached;
    // a new policy must invalidate the cached generation like the revocation
    // case above does.
    bump_policy_epoch(&state).await?;

    let ip_denied_run = seed_run(&pool, "ip-denied", host, Some(ip_denied.id), None).await?;
    let ip_denied_token = job_token(&state, ip_denied_run, &["inventory:read"]).await?;
    let (status, _) = policy_with_ip(
        &app,
        None,
        Some(&ip_denied_token),
        "dcim.device",
        host,
        "198.51.100.25",
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an in-range IP deny applies to the job-bound policy"
    );
    let (status, _) = policy_with_ip(
        &app,
        Some(&ip_denied.cookie),
        None,
        "dcim.device",
        host,
        "198.51.100.25",
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the same actor's interactive request sees the same IP deny"
    );
    // Outside its range the same DENY must not fire; otherwise an ignored IP and
    // a dropped DENY would be indistinguishable.
    let (status, _) = policy_with_ip(
        &app,
        None,
        Some(&ip_denied_token),
        "dcim.device",
        host,
        "203.0.113.8",
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an out-of-range IP deny does not apply"
    );

    let ip_granted_run = seed_run(&pool, "ip-granted", host, Some(ip_granted.id), None).await?;
    let ip_granted_token = job_token(&state, ip_granted_run, &["inventory:read"]).await?;
    let (status, _) = policy_with_ip(
        &app,
        None,
        Some(&ip_granted_token),
        "dcim.device",
        host,
        "203.0.113.8",
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an out-of-range IP allow does not grant"
    );
    let (status, _) = policy_with_ip(
        &app,
        None,
        Some(&ip_granted_token),
        "dcim.device",
        host,
        "198.51.100.25",
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "an in-range IP allow grants");

    let window_granted_run =
        seed_run(&pool, "window-granted", host, Some(window_granted.id), None).await?;
    let window_granted_token = job_token(&state, window_granted_run, &["inventory:read"]).await?;
    let (status, _) = policy_with_ip(
        &app,
        None,
        Some(&window_granted_token),
        "dcim.device",
        host,
        "203.0.113.8",
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a grant outside its time window does not grant"
    );

    // --- Invalid token ceilings stay refused. -------------------------------
    let write_scope_run = seed_run(&pool, "write-scope", host, Some(allowed.id), None).await?;
    let write_scope_token = job_token(&state, write_scope_run, &["inventory:update"]).await?;
    let (status, _) = policy(&app, Some(&write_scope_token), "dcim.device", host).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a token without an inventory read ceiling cannot read the policy"
    );

    // --- No initiator: the run group has nobody to authorize as. ------------
    let no_actor_run = seed_run(&pool, "no-actor", host, None, None).await?;
    let no_actor_token = job_token(&state, no_actor_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&no_actor_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "run without an initiator");

    // --- Disabled and deleted initiators stop authorizing immediately. ------
    let disabled = seed_actor(&app, &pool, &prefix, "disabled", true, true, None).await?;
    let disabled_run = seed_run(&pool, "disabled", host, Some(disabled.id), None).await?;
    let disabled_token = job_token(&state, disabled_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&disabled_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::OK, "active initiator");
    sqlx::query("UPDATE identity_user SET status = 'inactive' WHERE id = $1")
        .bind(disabled.id)
        .execute(&pool)
        .await?;
    let (status, _) = policy(&app, Some(&disabled_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "deactivated initiator");

    let deleted = seed_actor(&app, &pool, &prefix, "deleted", true, true, None).await?;
    let deleted_run = seed_run(&pool, "deleted", host, Some(deleted.id), None).await?;
    let deleted_token = job_token(&state, deleted_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&deleted_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::OK, "present initiator");
    // `playbook_run_group.requested_by_user_id` is ON DELETE SET NULL, so a
    // deleted initiator leaves the run without a re-checkable subject.
    sqlx::query("DELETE FROM identity_user WHERE id = $1")
        .bind(deleted.id)
        .execute(&pool)
        .await?;
    let (status, _) = policy(&app, Some(&deleted_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "deleted initiator");

    // --- Grants removed after issuance are not restored by the token. -------
    let revoked_grants =
        seed_actor(&app, &pool, &prefix, "revoked-grants", true, true, None).await?;
    let revoked_run =
        seed_run(&pool, "revoked-grants", host, Some(revoked_grants.id), None).await?;
    let revoked_token = job_token(&state, revoked_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&revoked_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::OK, "granted initiator");
    sqlx::query("DELETE FROM rbac_policy WHERE name LIKE $1")
        .bind(format!("{}-%", revoked_grants.username))
        .execute(&pool)
        .await?;
    bump_policy_epoch(&state).await?;
    let (status, _) = policy(&app, Some(&revoked_token), "dcim.device", host).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "grants removed after token issuance"
    );

    // An SP token may read only its bound host's policy with current grants.
    let service_principal = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO service_principal (id, name, slug, kind) VALUES ($1, $2, $3, 'playbook')",
    )
    .bind(service_principal)
    .bind(format!("{prefix}-principal"))
    .bind(format!("{prefix}-principal"))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1, 'allow', $2, $3, $4, '[]')")
        .bind(format!("{prefix}-principal-allow"))
        .bind(json!([Action::Read]))
        .bind(json!([ResourceType::Inventory, ResourceType::ConnectionTarget]))
        .bind(json!([format!("service_principal:{service_principal}")]))
        .execute(&pool)
        .await?;
    let scheduled_run = seed_run(&pool, "scheduled", host, None, Some(service_principal)).await?;
    let scheduled_group: Uuid = sqlx::query_scalar("UPDATE playbook_run_group SET status='leased', lease_owner=$2, leased_at=now(), lease_expires_at=now()+interval '5 minutes' WHERE id=(SELECT run_group_id FROM playbook_run WHERE id=$1) RETURNING id")
        .bind(scheduled_run)
        .bind("scheduled-fixture")
        .fetch_one(&pool)
        .await?;
    sqlx::query("UPDATE playbook_run SET status='leased', lease_owner=$2, lease_expires_at=now()+interval '5 minutes', started_at=NULL WHERE id=$1")
        .bind(scheduled_run)
        .bind("scheduled-fixture")
        .execute(&pool)
        .await?;
    let started = state
        .services
        .playbooks
        .start_leased_run_group(scheduled_group, "scheduled-fixture")
        .await?;
    let scheduled_token = started
        .sandbox_run_tokens
        .get(&scheduled_run)
        .ok_or("missing sandbox token")?;
    let (status, body) = policy(&app, Some(scheduled_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::OK, "bound service-principal policy");
    assert_eq!(body["host"]["object_id"], json!(host));
    let (status, _) = policy(&app, Some(scheduled_token), "dcim.device", peer).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "unbound host");
    {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;
        let site_path = format!("/api/v1/inventory/sites/{site}");
        for (method, uri) in [
            ("GET", "/api/v1/inventory/sites"),
            ("PATCH", site_path.as_str()),
        ] {
            let request = Request::builder()
                .method(method)
                .uri(uri)
                .header("authorization", format!("Bearer {scheduled_token}"))
                .body(Body::empty())?;
            let response = app.clone().oneshot(request).await?;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {uri}"
            );
        }
    }
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/inventory/ip_ranges",
        Some(
            &json!({
                "start_address": "198.51.100.100",
                "end_address": "198.51.100.102",
                "status": "active"
            })
            .to_string(),
        ),
        Some(&admin),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED);
    let range: Value = serde_json::from_slice(&body)?;
    let (status, _) = common::request(
        &app,
        "POST",
        "/api/v1/inventory/dataflows",
        Some(&json!({
            "name": format!("{prefix}-range-flow"),
            "status": "active",
            "sources": [{"object_type": "dcim.device", "object_id": host, "address_mode": "all"}],
            "destinations": [{"object_type": "ipam.iprange", "object_id": range["id"]}],
        }).to_string()),
        Some(&admin),
    ).await?;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        policy(&app, Some(scheduled_token), "dcim.device", host)
            .await?
            .0,
        StatusCode::OK,
        "the current actor may read the referenced range"
    );
    let deny_range = Uuid::now_v7();
    sqlx::query("INSERT INTO rbac_policy (id,name,effect,actions,resource_types,subjects,resources,constraints) VALUES ($1,$2,'deny',$3,$4,$5,'[]',$6)")
        .bind(deny_range)
        .bind(format!("{prefix}-principal-range-deny"))
        .bind(json!([Action::Read]))
        .bind(json!([ResourceType::Inventory]))
        .bind(json!([format!("service_principal:{service_principal}")]))
        .bind(json!({"attributes": {"object_type": "ipam.iprange"}}))
        .execute(&pool)
        .await?;
    assert_eq!(
        policy(&app, Some(scheduled_token), "dcim.device", host)
            .await?
            .0,
        StatusCode::FORBIDDEN,
        "a job token must not expand a range its live actor cannot read"
    );
    sqlx::query("DELETE FROM rbac_policy WHERE id = $1")
        .bind(deny_range)
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM rbac_policy WHERE name = $1")
        .bind(format!("{prefix}-principal-allow"))
        .execute(&pool)
        .await?;
    assert_eq!(
        policy(&app, Some(scheduled_token), "dcim.device", host)
            .await?
            .0,
        StatusCode::FORBIDDEN,
        "a live token does not restore a revoked grant"
    );
    let artifact_token = job_token(&state, scheduled_run, &["artifact:create"]).await?;
    assert!(
        state
            .services
            .playbooks
            .validate_artifact_job_token(&artifact_token, chrono::Utc::now())
            .await
            .is_ok()
    );
    assert!(
        state
            .services
            .playbooks
            .validate_inventory_rest_job_token(&artifact_token, chrono::Utc::now())
            .await
            .is_err()
    );
    let artifact_input = || CreateArtifactInput {
        artifact_type: "test_summary".into(),
        name: "run-summary".into(),
        content_type: Some("text/plain".into()),
        content_json: None,
        content_text: Some("synthetic result".into()),
    };
    let playbooks = &state.services.playbooks;
    let artifact = playbooks
        .create_artifact_with_job_token(
            scheduled_run,
            &artifact_token,
            artifact_input(),
            JobTokenAudience::Sandbox,
            chrono::Utc::now(),
        )
        .await?;
    assert_eq!(artifact.run_id, scheduled_run);
    let supervisor_token =
        job_token_with_audience(&state, scheduled_run, "supervisor", &["artifact:create"]).await?;
    assert!(
        state
            .services
            .playbooks
            .validate_artifact_job_token(&supervisor_token, chrono::Utc::now())
            .await
            .is_err()
    );
    sqlx::query("UPDATE playbook_run SET target_id = $2 WHERE id = $1")
        .bind(scheduled_run)
        .bind(Uuid::now_v7())
        .execute(&pool)
        .await?;
    assert!(
        state
            .services
            .playbooks
            .validate_artifact_job_token(&artifact_token, chrono::Utc::now())
            .await
            .is_err()
    );
    sqlx::query("UPDATE playbook_run SET target_id = $2 WHERE id = $1")
        .bind(scheduled_run)
        .bind(host)
        .execute(&pool)
        .await?;
    sqlx::query(
        "UPDATE service_principal SET status = 'revoked', revoked_at = now() WHERE id = $1",
    )
    .bind(service_principal)
    .execute(&pool)
    .await?;
    assert!(
        state
            .services
            .playbooks
            .validate_artifact_job_token(&artifact_token, chrono::Utc::now())
            .await
            .is_err(),
        "revoked service principal"
    );
    assert!(
        playbooks
            .create_artifact_with_job_token(
                scheduled_run,
                &artifact_token,
                artifact_input(),
                JobTokenAudience::Sandbox,
                chrono::Utc::now(),
            )
            .await
            .is_err()
    );

    // --- Revoked, expired tokens and finished runs fail authentication. -----
    let revoked_token_run = seed_run(&pool, "revoked-token", host, Some(allowed.id), None).await?;
    let revoked = job_token(&state, revoked_token_run, &["inventory:read"]).await?;
    let (status, _) = policy(&app, Some(&revoked), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::OK, "token before revocation");
    sqlx::query("UPDATE playbook_job_token SET status = 'revoked' WHERE run_id = $1")
        .bind(revoked_token_run)
        .execute(&pool)
        .await?;
    let (status, _) = policy(&app, Some(&revoked), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "revoked job token");

    let expired_token_run = seed_run(&pool, "expired-token", host, Some(allowed.id), None).await?;
    let expired = job_token(&state, expired_token_run, &["inventory:read"]).await?;
    sqlx::query(
        "UPDATE playbook_job_token SET issued_at = now() - interval '2 hours', expires_at = now() - interval '1 hour' WHERE run_id = $1",
    )
    .bind(expired_token_run)
    .execute(&pool)
    .await?;
    let (status, _) = policy(&app, Some(&expired), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "expired job token");

    let finished_run = seed_run(&pool, "finished", host, Some(allowed.id), None).await?;
    let finished_token = job_token(&state, finished_run, &["inventory:read"]).await?;
    sqlx::query("UPDATE playbook_run SET status = 'succeeded', finished_at = now() WHERE id = $1")
        .bind(finished_run)
        .execute(&pool)
        .await?;
    let (status, _) = policy(&app, Some(&finished_token), "dcim.device", host).await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "finished run");

    // --- External session and PAT behavior is unchanged. --------------------
    // The same actor's interactive session is not narrowed to a run target.
    let (status, _) = policy_with(&app, Some(&allowed.cookie), None, "dcim.device", peer).await?;
    assert_eq!(status, StatusCode::OK, "external session is unchanged");
    let (status, _) = policy_with(
        &app,
        Some(&inventory_only.cookie),
        None,
        "dcim.device",
        host,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "external session keeps its connection-target visibility gate"
    );
    let (status, token_body) = common::request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(
            &json!({
                "name": format!("{prefix}-pat"),
                "scopes": [{"action": "read", "resource_type": "inventory", "resource_pattern": "*"}],
            })
            .to_string(),
        ),
        Some(&admin),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "admin PAT creation must succeed"
    );
    let token_body: Value = serde_json::from_slice(&token_body)?;
    let pat = token_body["token_value"]
        .as_str()
        .ok_or("PAT token value")?
        .to_string();
    // A personal API token carries no job binding, so it is not narrowed to one
    // host: it reads both the host and the peer under its user's policies.
    for target in [host, peer] {
        let (status, _) = policy_with(&app, None, Some(&pat), "dcim.device", target).await?;
        assert_eq!(status, StatusCode::OK, "external PAT on {target}");
    }

    drop(app);
    drop(state);
    drop(pool);
    isolated_app::shutdown(harness).await
}

/// PIP-533: a job token is minted for exactly one surface. The supervisor
/// callback token is refused on inventory REST, and the sandbox inventory token
/// is refused on the run callback surface; the audience is the discriminator,
/// not the endpoint shape alone.
#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn job_token_audience_separates_supervisor_and_sandbox_surfaces() -> TestResult {
    let harness = isolated_app::harness("pip533_job_audience", 8).await?;
    let state = harness.state.clone();
    let pool: PgPool = state.db_pool.clone();
    let app = harness.app.clone();

    let prefix = format!("pip533-audience-{}", common::unique_suffix());
    let (host, _) = common::seed_device(&pool, &prefix).await?;
    let owner = seed_actor(&app, &pool, &prefix, "owner", true, true, None).await?;
    let run = seed_run(&pool, "audience", host, Some(owner.id), None).await?;

    let sandbox = job_token_with_audience(
        &state,
        run,
        "sandbox",
        &["inventory:read", "artifact:create"],
    )
    .await?;
    let (status, _) =
        common::request_with_auth(&app, "GET", VM_TYPES, None, None, Some(&sandbox)).await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "sandbox token is accepted on inventory REST"
    );

    let supervisor =
        job_token_with_audience(&state, run, "supervisor", &["inventory:read"]).await?;
    let (status, _) =
        common::request_with_auth(&app, "GET", VM_TYPES, None, None, Some(&supervisor)).await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "supervisor token is refused on inventory REST"
    );

    let artifact =
        json!({"artifact_type": "log", "name": "audience-probe", "content_text": "probe"})
            .to_string();
    let callback_uri = format!("/api/v1/playbooks/runs/{run}/artifacts");
    let (status, _) = common::request_with_auth(
        &app,
        "POST",
        &callback_uri,
        Some(&artifact),
        None,
        Some(&sandbox),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "sandbox token is refused on a supervisor callback"
    );

    // The same callback succeeds only with a supervisor-audience token, so the
    // refusal above is the audience split rather than the endpoint rejecting
    // every job token.
    let supervisor_artifact =
        job_token_with_audience(&state, run, "supervisor", &["artifact:create"]).await?;
    let (status, body) = common::request_with_auth(
        &app,
        "POST",
        &callback_uri,
        Some(&artifact),
        None,
        Some(&supervisor_artifact),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "supervisor token is accepted on its own callback surface: {}",
        String::from_utf8_lossy(&body)
    );

    drop(app);
    drop(state);
    drop(pool);
    isolated_app::shutdown(harness).await
}

async fn policy(
    app: &axum::Router,
    bearer: Option<&str>,
    host_type: &str,
    host_id: Uuid,
) -> TestResult<(StatusCode, Value)> {
    policy_with(app, None, bearer, host_type, host_id).await
}

async fn policy_with(
    app: &axum::Router,
    cookie: Option<&str>,
    bearer: Option<&str>,
    host_type: &str,
    host_id: Uuid,
) -> TestResult<(StatusCode, Value)> {
    let uri = format!("{POLICY}?host_type={host_type}&host_id={host_id}");
    let (status, body) = common::request_with_auth(app, "GET", &uri, None, cookie, bearer).await?;
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body)?
    };
    Ok((status, value))
}

/// Like `policy_with`, but sends an explicit client IP so an `ip_range`
/// constraint evaluates against a controlled request scope.
async fn policy_with_ip(
    app: &axum::Router,
    cookie: Option<&str>,
    bearer: Option<&str>,
    host_type: &str,
    host_id: Uuid,
    request_ip: &str,
) -> TestResult<(StatusCode, Value)> {
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    let uri = format!("{POLICY}?host_type={host_type}&host_id={host_id}");
    let mut builder = Request::builder()
        .method("GET")
        .uri(uri)
        .header("x-forwarded-for", request_ip);
    if let Some(cookie) = cookie {
        builder = builder.header("cookie", cookie);
    }
    if let Some(bearer) = bearer {
        builder = builder.header("authorization", format!("Bearer {bearer}"));
    }
    let request = builder
        .body(Body::empty())
        .map_err(|error| format!("build policy request: {error}"))?;
    let response = app.clone().oneshot(request).await?;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    let value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body[..])?
    };
    Ok((status, value))
}

async fn job_token(state: &AppState, run_id: Uuid, scopes: &[&str]) -> TestResult<String> {
    job_token_with_audience(state, run_id, "sandbox", scopes).await
}

async fn job_token_with_audience(
    state: &AppState,
    run_id: Uuid,
    audience: &str,
    scopes: &[&str],
) -> TestResult<String> {
    // Seed the persisted token directly so `issued_at` and `expires_at` share the
    // database clock; the token shape and hash are the canonical ones the
    // middleware validates (`pjt_<uuid>_<secret>`, sha256 hex).
    let token_id = Uuid::now_v7();
    let secret = Uuid::now_v7().simple().to_string();
    let raw_token = format!("pjt_{token_id}_{secret}");
    let token_prefix = format!("pjt_{}", &secret[..8]);
    let scope_values = serde_json::json!(scopes);
    sqlx::query(
        "INSERT INTO playbook_job_token (
             id, run_id, target_kind, target_id, source_kind, source_id,
             token_hash, token_prefix, scopes, issued_at, expires_at, metadata
         )
         SELECT $1, run.id, run.target_kind, run.target_id, run.source_kind, run.source_id,
                encode(sha256($2::bytea), 'hex'), $3, $4, now(), now() + interval '1 hour',
                 jsonb_build_object('audience', $6, 'owner_user_id', run_group.requested_by_user_id,
                     'service_principal_id', run_group.service_principal_id,
                     'dispatch_id', run_group.dispatch_id, 'dispatch_attempt', run_group.dispatch_attempt)
         FROM playbook_run AS run
         JOIN playbook_run_group AS run_group ON run_group.id = run.run_group_id
         WHERE run.id = $5",
    )
    .bind(token_id)
    .bind(&raw_token)
    .bind(&token_prefix)
    .bind(&scope_values)
    .bind(run_id)
    .bind(audience)
    .execute(&state.db_pool)
    .await?;
    Ok(raw_token)
}

async fn seed_run(
    pool: &PgPool,
    label: &str,
    target: Uuid,
    requested_by: Option<Uuid>,
    service_principal: Option<Uuid>,
) -> TestResult<Uuid> {
    let workspace = project_workspace::seed_workspace(
        pool,
        InventorySelection::Native {
            sources: vec!["inventory.yml".into()],
            ssh_record_id: None,
        },
    )
    .await?;
    let group = Uuid::now_v7();
    let run = Uuid::now_v7();
    let source = Uuid::now_v7();
    let hostname = format!("policy-{label}-{target}");
    let launch = workspace.launch_spec(vec![ResolvedTarget {
        hostname: hostname.clone(),
        target_id: Some(target),
        source_id: Some(source),
    }]);
    let scheduled_for = service_principal.map(|_| chrono::Utc::now());
    let schedule = match service_principal {
        Some(service_principal) => {
            let schedule = Uuid::now_v7();
            sqlx::query("INSERT INTO playbook_schedule (id, template_id, targets, service_principal_id, name, cron_expression, enabled) VALUES ($1, $2, $3, $4, $5, '* * * * *', false)")
                .bind(schedule)
                .bind(workspace.template.id)
                .bind(serde_json::to_value(&workspace.template.inventory)?)
                .bind(service_principal)
                .bind(format!("PIP-211 job policy {label} schedule"))
                .execute(pool)
                .await?;
            sqlx::query("INSERT INTO playbook_schedule_occurrence(schedule_id,scheduled_for,fired_at,created_at,updated_at) VALUES ($1,$2,$2,now(),now())")
                .bind(schedule)
                .bind(scheduled_for)
                .execute(pool)
                .await?;
            Some(schedule)
        }
        None => None,
    };
    let trigger_kind = if schedule.is_some() {
        "schedule"
    } else {
        "manual"
    };
    sqlx::query("INSERT INTO playbook_run_group(id,template_id,launch_spec,requested_by_user_id,service_principal_id,trigger_kind,schedule_id,scheduled_for,status,total_runs) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'running',1)")
        .bind(group)
        .bind(workspace.template.id)
        .bind(serde_json::to_value(&launch)?)
        .bind(requested_by)
        .bind(service_principal)
        .bind(trigger_kind)
        .bind(schedule)
        .bind(scheduled_for)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO playbook_run(id,run_group_id,hostname,target_kind,target_id,source_kind,source_id,status,started_at) VALUES ($1,$2,$3,'connection_target',$4,'device',$5,'running',now())")
        .bind(run)
        .bind(group)
        .bind(hostname)
        .bind(target)
        .bind(source)
        .execute(pool)
        .await?;
    Ok(run)
}

async fn seed_actor(
    app: &axum::Router,
    pool: &PgPool,
    prefix: &str,
    tag: &str,
    inventory: bool,
    connection_target: bool,
    denied_peer: Option<Uuid>,
) -> TestResult<Actor> {
    let id = Uuid::now_v7();
    let username = format!("{prefix}-{tag}-{}", common::unique_suffix());
    sqlx::query("INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')")
        .bind(id)
        .bind(&username)
        .bind(format!("{username}@test.local"))
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) SELECT $1, c.password_hash, now() FROM auth_user_credential c JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2")
        .bind(id)
        .bind(common::TEST_ADMIN_USERNAME)
        .execute(pool)
        .await?;
    let subjects = json!([format!("user:{id}")]);
    let mut resources = Vec::new();
    if inventory {
        resources.push(ResourceType::Inventory);
    }
    if connection_target {
        resources.push(ResourceType::ConnectionTarget);
    }
    if !resources.is_empty() {
        sqlx::query("INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1, 'allow', $2, $3, $4, '[]')")
            .bind(format!("{username}-allow"))
            .bind(json!([Action::Read]))
            .bind(json!(resources))
            .bind(&subjects)
            .execute(pool)
            .await?;
    }
    if let Some(peer) = denied_peer {
        sqlx::query("INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources) VALUES ($1, 'deny', $2, $3, $4, $5)")
            .bind(format!("{username}-deny"))
            .bind(json!([Action::Read]))
            .bind(json!([ResourceType::ConnectionTarget]))
            .bind(&subjects)
            .bind(json!([format!("connection_target:{peer}")]))
            .execute(pool)
            .await?;
    }
    let cookie = common::login_and_get_cookie(app, &username, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or("actor login failed")?;
    Ok(Actor {
        id,
        username,
        cookie,
    })
}

/// Add one extra `Read × CONNECTION_TARGET` policy for an already-seeded actor.
/// The constraint is stored verbatim, so the real `ip_range`/`time_window`
/// evaluator runs instead of a hand-rolled shortcut.
async fn seed_constrained_policy(
    pool: &PgPool,
    prefix: &str,
    tag: &str,
    actor_id: Uuid,
    effect: &str,
    constraints: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources, constraints) VALUES ($1, $2, $3, $4, $5, '[]', $6)",
    )
    .bind(format!("{prefix}-{tag}-constrained"))
    .bind(effect)
    .bind(json!([Action::Read]))
    .bind(json!([ResourceType::ConnectionTarget]))
    .bind(json!([format!("user:{actor_id}")]))
    .bind(constraints)
    .execute(pool)
    .await?;
    Ok(())
}

async fn bump_policy_epoch(state: &AppState) -> TestResult {
    let mut redis = state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

async fn inventory_fixture_tx(
    state: &AppState,
    actor: Uuid,
) -> Result<Transaction<'static, Postgres>, AppError> {
    InventoryMutationContext::native_request(
        state.services.policy_evaluation.clone(),
        state.services.user_api_tokens.clone(),
        RequestContext::new(
            Some(actor),
            "session".to_string(),
            None,
            Uuid::now_v7().to_string(),
            RequestAuth::default(),
        ),
    )
    .scope(write_transaction::begin(&state.db_pool))
    .await
}

async fn ip(state: &AppState, actor: Uuid, value: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let mut tx = inventory_fixture_tx(state, actor).await?;
    sqlx::query("INSERT INTO ipam_ipaddress (id, custom_field_data, address, status, dns_name, description, comments) VALUES ($1, '{}', $2::inet, 'active', '', '', '')")
        .bind(id)
        .bind(value)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(id)
}

async fn assign(state: &AppState, actor: Uuid, host: Uuid, ids: &[Uuid]) -> TestResult<Uuid> {
    let interface = Uuid::now_v7();
    let mut tx = inventory_fixture_tx(state, actor).await?;
    sqlx::query("INSERT INTO dcim_interface (id, custom_field_data, device_id, name, _name, label, description, type, enabled, mgmt_only, mark_connected) VALUES ($1, '{}', $2, $3, $3, '', '', 'virtual', true, false, false)")
        .bind(interface)
        .bind(host)
        .bind(format!("if-{interface}"))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE ipam_ipaddress SET assigned_object_id = $2, assigned_object_type_id = (SELECT id FROM inventory_content_type WHERE app_label = 'dcim' AND model = 'interface') WHERE id = ANY($1)")
        .bind(ids)
        .bind(interface)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(interface)
}

async fn seed_virtual_machine(
    state: &AppState,
    actor: Uuid,
    id: Uuid,
    name: &str,
    site: Uuid,
    role: Uuid,
) -> TestResult {
    let mut tx = inventory_fixture_tx(state, actor).await?;
    sqlx::query("INSERT INTO virtualization_virtualmachine (id,custom_field_data,name,status,comments,description,interface_count,virtual_disk_count,serial,start_on_boot,site_id,role_id) VALUES ($1,'{}',$2,'active','','',0,0,'','',$3,$4)")
        .bind(id)
        .bind(name)
        .bind(site)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}
