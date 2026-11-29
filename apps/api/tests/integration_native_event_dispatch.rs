//! Native event-rule dispatch over the canonical service principal.
//!
//! `capture_native_deliveries` turns one eligible, transaction-authenticated
//! native inventory event into a typed native delivery; `dispatch_native_deliveries`
//! hands that delivery to the existing playbook queue as one event-triggered run
//! group owned by the configured service principal. The fixture is the same
//! isolated PostgreSQL/Redis harness and loopback image resolver the other launch
//! suites use. Every grant is an exact action on an exact canonical resource; the
//! admin session only provisions the Site fixture.

mod common;

#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::time::Duration;

use axum::http::StatusCode;
use common::execution_image_resolver::ExecutionImageResolver;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request};
use piping_backend::contexts::event_rules::{
    capture_native_deliveries, dispatch_native_deliveries,
};
use piping_contracts::playbook_runner::{SnapshotContent, SnapshotEntry, snapshot_tree_sha256};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::inventory::application::mutation_context::{
    InternalMutationOrigin, InventoryMutationContext,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::write_transaction;
use piping_inventory_domain::secrets::application::{
    JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE, SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE,
};
use piping_inventory_domain::secrets::domain::SecretUsageBinding;
use piping_inventory_domain::secrets::infrastructure::SecretRepository;
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

struct PlaybookFixture {
    template: Uuid,
    service_principal: Uuid,
    secret: Uuid,
}

/// Seed one native job template and the playbook principal that will execute it.
///
/// The template declares one runtime secret; the launch gate therefore needs the
/// template's env binding and the principal's credential binding, not just a
/// policy. Both bindings are written through the canonical secret repository.
async fn seed_playbook(
    harness: &isolated_app::Harness,
    suffix: &str,
) -> TestResult<PlaybookFixture> {
    let pool = &harness.state.db_pool;
    let project = Uuid::now_v7();
    let revision = Uuid::now_v7();
    let environment = Uuid::now_v7();
    let template = Uuid::now_v7();
    let service_principal = Uuid::now_v7();
    let secret = Uuid::now_v7();

    let entries = vec![
        SnapshotEntry {
            path: "inventory.yml".into(),
            content: SnapshotContent::File {
                bytes: b"all:\n  hosts: {}\n".to_vec(),
                executable: false,
            },
        },
        SnapshotEntry {
            path: "site.yml".into(),
            content: SnapshotContent::File {
                bytes: b"---\n- hosts: all\n  tasks: []\n".to_vec(),
                executable: false,
            },
        },
    ];
    let digest = snapshot_tree_sha256(&entries)?;

    sqlx::query(
        "INSERT INTO service_principal (id, name, slug, kind) VALUES ($1, $2, $3, 'playbook')",
    )
    .bind(service_principal)
    .bind(format!("native-event-sp-{suffix}"))
    .bind(format!("native-event-sp-{suffix}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO secrets_variable (id, key, is_masked, is_protected) VALUES ($1, $2, true, false)",
    )
    .bind(secret)
    .bind(format!("native-event-secret-{}", secret.simple()))
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO playbook_project (id, name, source) VALUES ($1, $2, $3)")
        .bind(project)
        .bind(format!("native-event-project-{suffix}"))
        .bind(json!({"kind":"editable"}))
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO playbook_project_revision (revision_id, project_id, tree_sha256, entries) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(revision)
    .bind(project)
    .bind(digest)
    .bind(serde_json::to_value(entries)?)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE playbook_project SET current_revision_id = $2 WHERE id = $1")
        .bind(project)
        .bind(revision)
        .execute(pool)
        .await?;
    sqlx::query("INSERT INTO playbook_execution_environment (id, name, image) VALUES ($1, $2, $3)")
        .bind(environment)
        .bind(format!("native-event-ee-{suffix}"))
        .bind(format!(
            "registry.example/ansible@sha256:{}",
            "a".repeat(64)
        ))
        .execute(pool)
        .await?;
    let inventory = json!({"kind":"native", "sources":["inventory.yml"], "ssh_record_id":null});
    let options = json!({
        "argv": [], "extra_vars": {}, "limit": null, "env": {},
        "secret_refs": {"GRAD_TOKEN": secret}, "timeout_seconds": 60
    });
    sqlx::query(
        "INSERT INTO playbook_job_template \
             (id, name, project_id, execution_environment_id, workdir, playbook_paths, \
              revision_selection, inventory, options) \
         VALUES ($1, $2, $3, $4, '.', ARRAY['site.yml'], $5, $6, $7)",
    )
    .bind(template)
    .bind(format!("native-event-template-{suffix}"))
    .bind(project)
    .bind(environment)
    .bind(json!({"kind":"fixed", "revision_id": revision}))
    .bind(inventory)
    .bind(options)
    .execute(pool)
    .await?;

    let secrets = &harness.state.repositories.secrets;
    secrets
        .upsert_usage_binding(SecretUsageBinding {
            id: Uuid::now_v7(),
            consumer_type: JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE.into(),
            consumer_id: template,
            field_key: "GRAD_TOKEN".into(),
            owner_scope_type: ResourceType::PlaybookJobTemplate.as_str().into(),
            owner_scope_id: template,
            secret_id: secret,
        })
        .await?;
    secrets
        .upsert_usage_binding(SecretUsageBinding {
            id: Uuid::now_v7(),
            consumer_type: SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE.into(),
            consumer_id: service_principal,
            field_key: "GRAD_TOKEN".into(),
            owner_scope_type: ResourceType::ServicePrincipal.as_str().into(),
            owner_scope_id: service_principal,
            secret_id: secret,
        })
        .await?;

    Ok(PlaybookFixture {
        template,
        service_principal,
        secret,
    })
}

/// One exact, non-wildcard policy: these actions on this resource type and these
/// resource patterns, for one subject.
async fn grant(
    pool: &sqlx::PgPool,
    name: String,
    subject: &str,
    actions: Vec<Action>,
    resource_type: ResourceType,
    resources: Value,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy \
             (name, effect, actions, resource_types, subjects, resources, enabled) \
         VALUES ($1, 'allow', $2, $3, $4, $5, true)",
    )
    .bind(name)
    .bind(json!(actions))
    .bind(json!([resource_type]))
    .bind(json!([subject]))
    .bind(resources)
    .execute(pool)
    .await?;
    Ok(())
}

async fn bump_policy_cache(harness: &isolated_app::Harness) -> TestResult {
    let mut redis = harness.state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    Ok(())
}

/// Create the human author and grant exactly what activation and the live event
/// gate read: the author's Inventory write/read reach, the author's delegation to
/// the principal and template, and the principal's own template and secret reach.
async fn seed_author_and_grants(
    harness: &isolated_app::Harness,
    suffix: &str,
    fixture: &PlaybookFixture,
) -> TestResult<(Uuid, String)> {
    let pool = &harness.state.db_pool;
    let author = Uuid::now_v7();
    let username = format!("native-event-author-{author}");
    sqlx::query(
        "INSERT INTO identity_user (id, username, email, status, auth_source) \
         VALUES ($1, $2, $3, 'active', 'local')",
    )
    .bind(author)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id, password_hash, password_changed_at) \
         SELECT $1, c.password_hash, now() FROM auth_user_credential c \
           JOIN identity_user u ON u.id = c.user_id WHERE u.username = $2",
    )
    .bind(author)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    let cookie = common::login_and_get_cookie(&harness.app, &username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or("native-event author login failed")?;

    let author_subject = format!("user:{author}");
    let sp_subject = format!("service_principal:{}", fixture.service_principal);
    // Create is the route guard; Update+Execute is the activation gate; Read is
    // the per-object visibility compiler both principals run at capture/dispatch.
    grant(
        pool,
        format!("native-event-{suffix}-author-inventory"),
        &author_subject,
        vec![
            Action::Create,
            Action::Read,
            Action::Update,
            Action::Execute,
        ],
        ResourceType::Inventory,
        json!([]),
    )
    .await?;
    grant(
        pool,
        format!("native-event-{suffix}-author-template"),
        &author_subject,
        vec![Action::Execute, Action::ExecuteNative],
        ResourceType::PlaybookJobTemplate,
        json!([fixture.template.to_string()]),
    )
    .await?;
    grant(
        pool,
        format!("native-event-{suffix}-author-principal"),
        &author_subject,
        vec![Action::Execute],
        ResourceType::ServicePrincipal,
        json!([&sp_subject]),
    )
    .await?;
    grant(
        pool,
        format!("native-event-{suffix}-sp-template"),
        &sp_subject,
        vec![Action::Execute, Action::ExecuteNative],
        ResourceType::PlaybookJobTemplate,
        json!([fixture.template.to_string()]),
    )
    .await?;
    grant(
        pool,
        format!("native-event-{suffix}-sp-secret"),
        &sp_subject,
        vec![Action::Execute, Action::DelegateCredentials],
        ResourceType::SecretVariable,
        json!([fixture.secret.to_string()]),
    )
    .await?;
    bump_policy_cache(harness).await?;
    Ok((author, cookie))
}

/// The principal may read exactly its source Site, and nothing else.
async fn grant_sp_site_read(
    harness: &isolated_app::Harness,
    suffix: &str,
    fixture: &PlaybookFixture,
    site: Uuid,
) -> TestResult {
    grant(
        &harness.state.db_pool,
        format!("native-event-{suffix}-sp-site"),
        &format!("service_principal:{}", fixture.service_principal),
        vec![Action::Read],
        ResourceType::Inventory,
        json!([format!("inventory:{site}")]),
    )
    .await?;
    bump_policy_cache(harness).await
}

/// Create one native Site as the provisioning admin and return its eligible
/// outbox event. The admin session is fixture setup, not the behavior under test.
async fn create_site_and_event(
    harness: &isolated_app::Harness,
    site_name: &str,
) -> TestResult<(Uuid, Uuid)> {
    let payload = json!({
        "name": site_name,
        "slug": site_name,
        "status": "active",
    })
    .to_string();
    let (status, body) = request(
        &harness.app,
        "POST",
        "/api/v1/inventory/sites",
        Some(&payload),
        Some(&harness.cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "site fixture create: {}",
        String::from_utf8_lossy(&body)
    );
    let created: Value = serde_json::from_slice(&body)?;
    let site: Uuid = serde_json::from_value(created["id"].clone())?;
    let event: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_event_outbox WHERE object_id = $1 AND action = 'create'",
    )
    .bind(site)
    .fetch_one(&harness.state.db_pool)
    .await?;
    Ok((site, event))
}

/// POST one activated native rule and return its id and revision.
async fn create_native_rule(
    harness: &isolated_app::Harness,
    cookie: &str,
    suffix: &str,
    site_name: &str,
    fixture: &PlaybookFixture,
    enabled: bool,
) -> TestResult<(Uuid, i64)> {
    let mut body = json!({
        "name": format!("native-event-rule-{suffix}"),
        "object_types": ["dcim.site"],
        "event_types": ["create"],
        "conditions": [{"field": "name", "operator": "eq", "value": site_name}],
        "action_type": "native_job",
        "action_config": {
            "job_template_id": fixture.template,
            "service_principal_id": fixture.service_principal,
        },
    });
    if enabled {
        body["enabled"] = json!(true);
    }
    let payload = body.to_string();
    let (status, bytes) = request(
        &harness.app,
        "POST",
        "/api/v1/event-rules",
        Some(&payload),
        Some(cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "native rule create: {}",
        String::from_utf8_lossy(&bytes)
    );
    let rule: Value = serde_json::from_slice(&bytes)?;
    Ok((
        serde_json::from_value(rule["id"].clone())?,
        serde_json::from_value(rule["revision"].clone())?,
    ))
}

async fn harness_with_resolver(
    prefix: &str,
    redis_database: u8,
) -> TestResult<(isolated_app::Harness, ExecutionImageResolver)> {
    let resolver = ExecutionImageResolver::start().await?;
    let harness = isolated_app::harness_with(prefix, redis_database, |settings| {
        resolver.configure(settings)
    })
    .await?;
    Ok((harness, resolver))
}

async fn captured_site_rule(
    harness: &isolated_app::Harness,
) -> TestResult<(PlaybookFixture, Uuid, Uuid, Uuid, String)> {
    let suffix = Uuid::now_v7().simple().to_string();
    let fixture = seed_playbook(harness, &suffix).await?;
    let (_, cookie) = seed_author_and_grants(harness, &suffix, &fixture).await?;
    let site_name = format!("native-event-site-{suffix}");
    let (rule, _) =
        create_native_rule(harness, &cookie, &suffix, &site_name, &fixture, true).await?;
    let (site, event) = create_site_and_event(harness, &site_name).await?;
    grant_sp_site_read(harness, &suffix, &fixture, site).await?;
    let policy = format!("native-event-{suffix}-sp-site");
    capture_native_deliveries(&harness.state).await?;
    assert_eq!(
        dispatch_facts(&harness.state.db_pool, fixture.template, event).await?,
        ("queued".into(), 0, String::new(), 0),
        "the dispatch scenarios require a captured delivery"
    );
    Ok((fixture, rule, site, event, policy))
}

async fn dispatch_facts(
    pool: &sqlx::PgPool,
    template: Uuid,
    event: Uuid,
) -> TestResult<(String, i32, String, i64)> {
    Ok(sqlx::query_as(
        "SELECT d.status, d.attempts, COALESCE(d.last_error, ''), \
             (SELECT count(*) FROM playbook_run_group WHERE template_id = $2) \
         FROM inventory_event_delivery d WHERE d.event_id = $1",
    )
    .bind(event)
    .bind(template)
    .fetch_one(pool)
    .await?)
}

async fn wait_for_blocked_enqueue(pool: &sqlx::PgPool, blocker: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut tick = tokio::time::interval(Duration::from_millis(20));
        loop {
            tick.tick().await;
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<_, sqlx::Error>(());
            }
        }
    })
    .await??;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL, Redis and a loopback image resolver"]
async fn event_enqueue_rechecks_source_after_claim_lock() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_event_source_lock", 47).await?;
    let outcome = async {
        let (fixture, rule, site, event, policy) = captured_site_rule(&harness).await?;
        let pool = &harness.state.db_pool;
        let statuses: (String, Option<String>) = sqlx::query_as(
            "SELECT s.status, e.safe_projection->>'status' FROM dcim_site s \
             JOIN inventory_event_outbox e ON e.object_id = s.id WHERE e.id = $1",
        )
        .bind(event)
        .fetch_one(pool)
        .await?;
        assert_eq!(statuses, ("active".into(), Some("active".into())));
        sqlx::query("UPDATE rbac_policy SET constraints = $2 WHERE name = $1")
            .bind(policy)
            .bind(json!({"attributes": {"object_type": "dcim.site", "status": "active"}}))
            .execute(pool)
            .await?;
        bump_policy_cache(&harness).await?;
        let principal = harness
            .state
            .services
            .playbooks
            .load_validated_service_principal(fixture.service_principal)
            .await?;
        let projection: Value =
            sqlx::query_scalar("SELECT safe_projection FROM inventory_event_outbox WHERE id = $1")
                .bind(event)
                .fetch_one(pool)
                .await?;
        let mut visibility =
            piping_backend::api::event_object_visibility::EventObjectVisibility::for_principal(
                &harness.state,
                &principal,
            )
            .await?;
        assert!(
            visibility
                .allows(
                    &harness.state,
                    "dcim.site",
                    site,
                    "create",
                    Some(&projection)
                )
                .await?,
            "the original site must be visible before waiting for the claim lock"
        );
        let mut editor = pool.begin().await?;
        InventoryMutationContext::internal(InternalMutationOrigin::RestoreRun(Uuid::now_v7()))?
            .scope(write_transaction::initialize(&mut editor))
            .await?;
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *editor)
            .await?;
        sqlx::query("SELECT id FROM inventory_event_rule WHERE id = $1 FOR UPDATE")
            .bind(rule)
            .fetch_one(&mut *editor)
            .await?;
        let move_site_after_claim_wait = async {
            wait_for_blocked_enqueue(pool, blocker).await?;
            sqlx::query("UPDATE dcim_site SET status = 'planned' WHERE id = $1")
                .bind(site)
                .execute(&mut *editor)
                .await?;
            editor.commit().await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (dispatch, edit) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                dispatch_native_deliveries(&harness.state),
                move_site_after_claim_wait
            )
        })
        .await?;
        edit?;
        dispatch?;
        assert_eq!(
            dispatch_facts(pool, fixture.template, event).await?,
            ("failed".into(), 1, "launch_not_authorized".into(), 0)
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL, Redis and a loopback image resolver"]
async fn event_enqueue_uses_time_window_after_source_lock() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_event_window_lock", 50).await?;
    let outcome = async {
        let (fixture, _, site, event, policy) = captured_site_rule(&harness).await?;
        let pool = &harness.state.db_pool;
        let mut editor = pool.begin().await?;
        let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *editor)
            .await?;
        sqlx::query("SELECT id FROM dcim_site WHERE id = $1 FOR UPDATE")
            .bind(site)
            .fetch_one(&mut *editor)
            .await?;
        let start = chrono::Utc::now();
        let end = start + chrono::Duration::seconds(5);
        sqlx::query("UPDATE rbac_policy SET constraints = $2 WHERE name = $1")
            .bind(policy)
            .bind(json!({"time_window": {"start": start.to_rfc3339(), "end": end.to_rfc3339()}}))
            .execute(pool)
            .await?;
        let release_after_expiry = async {
            wait_for_blocked_enqueue(pool, blocker).await?;
            assert!(chrono::Utc::now() < end, "the grant must cover preflight");
            tokio::time::sleep_until(
                tokio::time::Instant::now() + (end - chrono::Utc::now()).to_std()?,
            )
            .await;
            editor.commit().await?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        };
        let (dispatch, edit) = tokio::time::timeout(Duration::from_secs(18), async {
            tokio::join!(
                dispatch_native_deliveries(&harness.state),
                release_after_expiry
            )
        })
        .await?;
        edit?;
        dispatch?;
        assert_eq!(
            dispatch_facts(pool, fixture.template, event).await?,
            ("failed".into(), 1, "launch_not_authorized".into(), 0)
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL, Redis and a loopback image resolver"]
async fn native_enqueue_defers_during_policy_write_and_rechecks_after_commit() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_event_policy_lock", 48).await?;
    let outcome = async {
        let (fixture, _, _, event, policy) = captured_site_rule(&harness).await?;
        let pool = &harness.state.db_pool;
        let mut edit = pool.begin().await?;
        sqlx::query("UPDATE rbac_policy SET enabled = false WHERE name = $1")
            .bind(policy)
            .execute(&mut *edit)
            .await?;
        tokio::time::timeout(
            Duration::from_secs(10),
            dispatch_native_deliveries(&harness.state),
        )
        .await??;
        assert_eq!(
            dispatch_facts(pool, fixture.template, event).await?,
            ("queued".into(), 0, String::new(), 0)
        );
        edit.commit().await?;
        dispatch_native_deliveries(&harness.state).await?;
        assert_eq!(
            dispatch_facts(pool, fixture.template, event).await?,
            ("failed".into(), 1, "launch_not_authorized".into(), 0)
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL, Redis and a loopback image resolver"]
async fn native_enqueue_rolls_back_group_if_audit_insert_fails() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_event_audit_rollback", 49).await?;
    let outcome = async {
        let (fixture, _, _, event, _) = captured_site_rule(&harness).await?;
        let pool = &harness.state.db_pool;
        sqlx::raw_sql(
            "CREATE SEQUENCE pip756_audit_attempt;
             CREATE FUNCTION pip756_record_audit_attempt() RETURNS trigger AS $$
             BEGIN
                 IF NEW.event_type = 'playbook.event.queued' THEN
                     PERFORM nextval('pip756_audit_attempt');
                 END IF;
                 RETURN NEW;
             END;
             $$ LANGUAGE plpgsql;
             CREATE TRIGGER pip756_record_audit_attempt BEFORE INSERT ON audit_event
                 FOR EACH ROW EXECUTE FUNCTION pip756_record_audit_attempt();",
        )
        .execute(pool)
        .await?;
        sqlx::query(
            "ALTER TABLE audit_event ADD CONSTRAINT pip756_queue_audit_fixture \
             CHECK (event_type <> 'playbook.event.queued')",
        )
        .execute(pool)
        .await?;
        dispatch_native_deliveries(&harness.state).await?;
        let attempted: bool = sqlx::query_scalar("SELECT is_called FROM pip756_audit_attempt")
            .fetch_one(pool)
            .await?;
        assert!(
            attempted,
            "the queued audit insertion must have been attempted"
        );
        assert_eq!(
            dispatch_facts(pool, fixture.template, event).await?,
            ("failed".into(), 1, "launch_unavailable".into(), 0)
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis plus a loopback execution-image resolver"]
async fn activated_native_rule_runs_one_event_group_as_its_service_principal() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_native_event", 42).await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let suffix = Uuid::now_v7().simple().to_string();
        let fixture = seed_playbook(&harness, &suffix).await?;
        let (_author, cookie) = seed_author_and_grants(&harness, &suffix, &fixture).await?;

        let site_name = format!("native-event-site-{suffix}");
        let (rule_id, rule_revision) =
            create_native_rule(&harness, &cookie, &suffix, &site_name, &fixture, true).await?;
        let activated: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
            "SELECT native_job_activated_at FROM inventory_event_rule WHERE id = $1",
        )
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        assert!(
            activated.is_some(),
            "explicit enabled:true must activate the rule"
        );

        // The event is written after activation, so it is a new event for this rule.
        let (site, event) = create_site_and_event(&harness, &site_name).await?;
        let eligible: bool = sqlx::query_scalar(
            "SELECT native_job_eligible FROM inventory_event_outbox WHERE id = $1",
        )
        .bind(event)
        .fetch_one(pool)
        .await?;
        assert!(
            eligible,
            "a transaction-authenticated native Site write must be eligible"
        );

        grant_sp_site_read(&harness, &suffix, &fixture, site).await?;
        capture_native_deliveries(&harness.state).await?;

        let deliveries: Vec<(Uuid, String, Option<Uuid>, Option<i64>)> = sqlx::query_as(
            "SELECT id, status, principal_id, native_job_rule_revision \
               FROM inventory_event_delivery WHERE event_id = $1 AND rule_id = $2",
        )
        .bind(event)
        .bind(rule_id)
        .fetch_all(pool)
        .await?;
        assert_eq!(deliveries.len(), 1, "one event/rule delivery");
        assert_eq!(deliveries[0].1, "queued");
        assert_eq!(deliveries[0].2, Some(fixture.service_principal));
        assert_eq!(deliveries[0].3, Some(rule_revision));

        // A repeated capture publishes nothing new.
        capture_native_deliveries(&harness.state).await?;
        let delivery_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inventory_event_delivery WHERE event_id = $1 AND rule_id = $2",
        )
        .bind(event)
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        assert_eq!(delivery_count, 1);

        // Two ticks race for the same queued delivery; the guarded insertion must
        // keep exactly one group. A later tick is a no-op.
        let (first, second) = tokio::join!(
            dispatch_native_deliveries(&harness.state),
            dispatch_native_deliveries(&harness.state)
        );
        first?;
        second?;
        dispatch_native_deliveries(&harness.state).await?;

        let groups: Vec<(Uuid, String, Option<Uuid>, Option<Uuid>, Value)> = sqlx::query_as(
            "SELECT id, trigger_kind, requested_by_user_id, service_principal_id, metadata \
               FROM playbook_run_group WHERE template_id = $1",
        )
        .bind(fixture.template)
        .fetch_all(pool)
        .await?;
        assert_eq!(groups.len(), 1, "exactly one event-triggered group");
        assert_eq!(groups[0].1, "event");
        assert_eq!(
            groups[0].2, None,
            "an event launch carries no requesting user"
        );
        assert_eq!(groups[0].3, Some(fixture.service_principal));
        let source_actor_id: Uuid =
            sqlx::query_scalar("SELECT actor_id::uuid FROM inventory_event_outbox WHERE id = $1")
                .bind(event)
                .fetch_one(pool)
                .await?;
        assert_ne!(source_actor_id, fixture.service_principal);
        assert_eq!(groups[0].4["source_actor_id"], json!(source_actor_id));

        let delivery: (String, Option<Uuid>) = sqlx::query_as(
            "SELECT status, run_group_id FROM inventory_event_delivery \
              WHERE event_id = $1 AND rule_id = $2",
        )
        .bind(event)
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        assert_eq!(delivery.0, "delivered");
        assert_eq!(delivery.1, Some(groups[0].0));

        let audit: (String, Option<Uuid>, Value) = sqlx::query_as(
            "SELECT actor_kind, actor_service_principal_id, metadata FROM audit_event \
              WHERE event_type = 'playbook.event.queued' \
                AND target_type = 'playbook_run_group' AND target_id = $1",
        )
        .bind(groups[0].0)
        .fetch_one(pool)
        .await?;
        assert_eq!(audit.0, "service_principal");
        assert_eq!(audit.1, Some(fixture.service_principal));
        assert_eq!(audit.2["audit_context"]["emitter"]["kind"], "worker");
        assert_eq!(
            audit.2["audit_context"]["correlation"]["causation_id"],
            json!(event),
            "the queued audit must name the triggering event"
        );
        assert_eq!(
            audit.2["audit_context"]["correlation"]["run_group_id"],
            json!(groups[0].0)
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis plus a loopback execution-image resolver"]
async fn native_rule_without_explicit_enable_is_not_activated() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_native_event_disabled", 43).await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let suffix = Uuid::now_v7().simple().to_string();
        let fixture = seed_playbook(&harness, &suffix).await?;
        let (_author, cookie) = seed_author_and_grants(&harness, &suffix, &fixture).await?;

        let site_name = format!("native-event-site-{suffix}");
        let (rule_id, _) =
            create_native_rule(&harness, &cookie, &suffix, &site_name, &fixture, false).await?;
        let (enabled, activated): (bool, Option<chrono::DateTime<chrono::Utc>>) = sqlx::query_as(
            "SELECT enabled, native_job_activated_at FROM inventory_event_rule WHERE id = $1",
        )
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        assert!(
            !enabled,
            "an absent enabled flag must not arm a native rule"
        );
        assert!(
            activated.is_none(),
            "an absent enabled flag must not activate"
        );

        let (site, event) = create_site_and_event(&harness, &site_name).await?;
        grant_sp_site_read(&harness, &suffix, &fixture, site).await?;
        capture_native_deliveries(&harness.state).await?;
        dispatch_native_deliveries(&harness.state).await?;

        let deliveries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inventory_event_delivery WHERE event_id = $1 AND rule_id = $2",
        )
        .bind(event)
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        assert_eq!(deliveries, 0, "an unactivated rule captures no delivery");
        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM playbook_run_group WHERE template_id = $1")
                .bind(fixture.template)
                .fetch_one(pool)
                .await?;
        assert_eq!(groups, 0, "an unactivated rule launches no group");
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis plus a loopback execution-image resolver"]
async fn canceled_queued_native_delivery_is_not_dispatched() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_native_event_cancel", 44).await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let suffix = Uuid::now_v7().simple().to_string();
        let fixture = seed_playbook(&harness, &suffix).await?;
        let (_author, cookie) = seed_author_and_grants(&harness, &suffix, &fixture).await?;

        let site_name = format!("native-event-site-{suffix}");
        let (rule_id, _) =
            create_native_rule(&harness, &cookie, &suffix, &site_name, &fixture, true).await?;
        let (site, event) = create_site_and_event(&harness, &site_name).await?;
        grant_sp_site_read(&harness, &suffix, &fixture, site).await?;
        capture_native_deliveries(&harness.state).await?;

        let delivery: Uuid = sqlx::query_scalar(
            "SELECT id FROM inventory_event_delivery WHERE event_id = $1 AND rule_id = $2",
        )
        .bind(event)
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        let (status, bytes) = request(
            &harness.app,
            "POST",
            &format!("/api/v1/event-rules/deliveries/{delivery}/cancel"),
            None,
            Some(&cookie),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "cancel: {}",
            String::from_utf8_lossy(&bytes)
        );

        dispatch_native_deliveries(&harness.state).await?;
        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM playbook_run_group WHERE template_id = $1")
                .bind(fixture.template)
                .fetch_one(pool)
                .await?;
        assert_eq!(groups, 0, "a canceled delivery launches nothing");
        let (status, run_group): (String, Option<Uuid>) = sqlx::query_as(
            "SELECT status, run_group_id FROM inventory_event_delivery WHERE id = $1",
        )
        .bind(delivery)
        .fetch_one(pool)
        .await?;
        assert_eq!(status, "canceled");
        assert_eq!(run_group, None);
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis plus a loopback execution-image resolver"]
async fn revoked_service_principal_is_not_dispatched() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_native_event_revoke", 45).await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let suffix = Uuid::now_v7().simple().to_string();
        let fixture = seed_playbook(&harness, &suffix).await?;
        let (_author, cookie) = seed_author_and_grants(&harness, &suffix, &fixture).await?;

        let site_name = format!("native-event-site-{suffix}");
        let (rule_id, _) =
            create_native_rule(&harness, &cookie, &suffix, &site_name, &fixture, true).await?;
        let (site, event) = create_site_and_event(&harness, &site_name).await?;
        grant_sp_site_read(&harness, &suffix, &fixture, site).await?;
        capture_native_deliveries(&harness.state).await?;

        sqlx::query(
            "UPDATE service_principal SET status = 'revoked', revoked_at = now() WHERE id = $1",
        )
        .bind(fixture.service_principal)
        .execute(pool)
        .await?;
        dispatch_native_deliveries(&harness.state).await?;

        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM playbook_run_group WHERE template_id = $1")
                .bind(fixture.template)
                .fetch_one(pool)
                .await?;
        assert_eq!(groups, 0, "a revoked principal launches nothing");
        let (status, run_group): (String, Option<Uuid>) = sqlx::query_as(
            "SELECT status, run_group_id FROM inventory_event_delivery \
              WHERE event_id = $1 AND rule_id = $2",
        )
        .bind(event)
        .bind(rule_id)
        .fetch_one(pool)
        .await?;
        assert!(
            status == "failed" || status == "dead_letter",
            "a revoked principal must fail the delivery, got {status}"
        );
        assert_eq!(run_group, None);
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis plus a loopback execution-image resolver"]
async fn historical_native_delivery_stays_skipped_after_explicit_activation() -> TestResult {
    let (harness, _resolver) = harness_with_resolver("pip756_native_event_legacy", 46).await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let suffix = Uuid::now_v7().simple().to_string();
        let fixture = seed_playbook(&harness, &suffix).await?;
        let (_author, cookie) = seed_author_and_grants(&harness, &suffix, &fixture).await?;

        let site_name = format!("native-event-site-{suffix}");
        let (site, event) = create_site_and_event(&harness, &site_name).await?;
        grant_sp_site_read(&harness, &suffix, &fixture, site).await?;
        // A legacy rule: enabled, native_job, but no configured native identity and
        // no activation; the old `principal_id` action shape is retained verbatim.
        let legacy_rule: Uuid = sqlx::query_scalar(
            "INSERT INTO inventory_event_rule \
                 (id, name, object_types, event_types, conditions, action_type, action_config, enabled) \
             VALUES ($1, $2, ARRAY['dcim.site'], ARRAY['create'], '[]'::jsonb, 'native_job', $3, true) \
             RETURNING id",
        )
        .bind(Uuid::now_v7())
        .bind(format!("native-event-legacy-{suffix}"))
        .bind(json!({
            "job_template_id": fixture.template,
            "principal_id": fixture.service_principal.to_string(),
        }))
        .fetch_one(pool)
        .await?;
        // A historical queued delivery: it predates managed captures and therefore
        // has no pinned rule revision.
        let delivery: Uuid = sqlx::query_scalar(
            "INSERT INTO inventory_event_delivery \
                 (event_id, rule_id, action_type, idempotency_key, principal_kind, principal_id, status) \
             VALUES ($1, $2, 'native_job', $3, 'service_principal', $4, 'queued') RETURNING id",
        )
        .bind(event)
        .bind(legacy_rule)
        .bind(format!("native-event-legacy-{suffix}"))
        .bind(fixture.service_principal)
        .fetch_one(pool)
        .await?;

        dispatch_native_deliveries(&harness.state).await?;
        let groups_before: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM playbook_run_group WHERE template_id = $1",
        )
        .bind(fixture.template)
        .fetch_one(pool)
        .await?;
        assert_eq!(groups_before, 0, "a legacy enabled rule is skipped");

        let patch = json!({
            "expected_revision": 1,
            "enabled": true,
            "action_config": {
                "job_template_id": fixture.template,
                "service_principal_id": fixture.service_principal,
            },
        })
        .to_string();
        let (status, bytes) = request(
            &harness.app,
            "PATCH",
            &format!("/api/v1/event-rules/{legacy_rule}/native-job"),
            Some(&patch),
            Some(&cookie),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "native-job activation: {}",
            String::from_utf8_lossy(&bytes)
        );
        let rule: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(rule["revision"], 2);
        assert!(rule["native_job_activated_at"].is_string());

        // Activation reauthorizes future events only; the historical queued
        // delivery still has no pinned revision and is not dispatched.
        capture_native_deliveries(&harness.state).await?;
        dispatch_native_deliveries(&harness.state).await?;
        let count_for_pre_activation_event: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM inventory_event_delivery WHERE rule_id = $1 AND event_id = $2",
        )
        .bind(legacy_rule)
        .bind(event)
        .fetch_one(pool)
        .await?;
        assert_eq!(count_for_pre_activation_event, 1, "no new capture for a pre-activation event");
        let groups_after: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM playbook_run_group WHERE template_id = $1",
        )
        .bind(fixture.template)
        .fetch_one(pool)
        .await?;
        assert_eq!(
            groups_after, 0,
            "historical deliveries stay skipped after activation"
        );
        let (status, run_group): (String, Option<Uuid>) = sqlx::query_as(
            "SELECT status, run_group_id FROM inventory_event_delivery WHERE id = $1",
        )
        .bind(delivery)
        .fetch_one(pool)
        .await?;
        assert_eq!(status, "queued");
        assert_eq!(run_group, None);
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}
