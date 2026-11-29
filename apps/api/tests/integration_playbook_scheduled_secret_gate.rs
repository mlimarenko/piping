//! Manual-selection and scheduled-fire service/persistence boundaries. The controlled authorizer
//! tests wiring, not the real access-control policy (covered by secret_gate).

#[path = "playbook_launch/approved.rs"]
mod approved;
mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use common::execution_image_resolver::ExecutionImageResolver;
use piping_backend::contexts::playbooks::application::secret_gate::require_service_principal_secret_binding;
use piping_backend::contexts::playbooks::application::{
    CreateScheduleInput, LaunchAuthorizationSnapshot, LaunchJobTemplateInput,
    PlaybookLaunchAuthorizer, PlaybookService,
};
use piping_backend::contexts::playbooks::domain::{LaunchSpec, automation_lifecycle_event};
use piping_backend::contexts::playbooks::infrastructure::AnsibleRunnerClient;
use piping_backend::contexts::playbooks::infrastructure::persistence::{
    PlaybookRepository, SqlxPlaybookRepository,
};
use piping_contracts::playbook_runner::{SnapshotContent, SnapshotEntry, snapshot_tree_sha256};
use piping_inventory_domain::access_control::application::OwnedStatusAuthority;
use piping_inventory_domain::access_control::domain::{Action, Principal, ResourceType};
use piping_inventory_domain::audit::application::AuditService;
use piping_inventory_domain::audit::domain::{AuditEmitterKind, AuditOutcome};
use piping_inventory_domain::audit::infrastructure::persistence::SqlxAuditRepository;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::secrets::application::{
    JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE, SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE,
};
use piping_inventory_domain::secrets::domain::SecretUsageBinding;
use piping_inventory_domain::secrets::infrastructure::{SecretRepository, SqlxSecretRepository};
use piping_inventory_domain::shared::request_context::RequestContext;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Default)]
struct Observed {
    owners: Vec<Uuid>,
    launches: Vec<(Principal, LaunchSpec)>,
    preflights: usize,
}

struct ControlledAuthorizer {
    allow_owner: bool,
    allow_launch: bool,
    allow_template: bool,
    usable_service_principal: Option<Uuid>,
    observed: Mutex<Observed>,
    remove_members_on_authorize: Option<(PgPool, Uuid)>,
    ssh_record_contexts: Vec<Uuid>,
    owner_pool: Option<PgPool>,
}

impl ControlledAuthorizer {
    fn new(allow_owner: bool, allow_launch: bool) -> Self {
        Self {
            allow_owner,
            allow_launch,
            allow_template: true,
            usable_service_principal: None,
            observed: Mutex::new(Observed::default()),
            remove_members_on_authorize: None,
            ssh_record_contexts: Vec::new(),
            owner_pool: None,
        }
    }
}

#[async_trait]
impl PlaybookLaunchAuthorizer for ControlledAuthorizer {
    // This double decides both questions itself, so it carries the inert
    // deny-all snapshot instead of a database read; the gate is the impl that
    // loads and reuses a real one.
    async fn authorize_owned_status_template(
        &self,
        _context: &RequestContext,
        _template_id: Uuid,
    ) -> Result<OwnedStatusAuthority, AppError> {
        if self.allow_launch {
            Ok(OwnedStatusAuthority::denied())
        } else {
            Err(AppError::Forbidden("current access denied".into()))
        }
    }
    async fn authorize_owned_status(
        &self,
        _principal: &Principal,
        _context: &RequestContext,
        _spec: &LaunchSpec,
        _authority: &OwnedStatusAuthority,
    ) -> Result<(), AppError> {
        if self.allow_launch {
            Ok(())
        } else {
            Err(AppError::Forbidden("current access denied".into()))
        }
    }

    async fn authorize_service_principal_use(
        &self,
        principal: &Principal,
        request_context: Option<&RequestContext>,
        service_principal_id: Uuid,
    ) -> Result<(), AppError> {
        let Principal::User { .. } = principal else {
            return Err(AppError::Forbidden(
                "delegation requires a user principal".into(),
            ));
        };
        request_context
            .ok_or_else(|| AppError::Forbidden("delegation requires a request context".into()))?
            .require_authenticated_user_id()?;
        if self.usable_service_principal == Some(service_principal_id) {
            Ok(())
        } else {
            Err(AppError::Forbidden("service principal use denied".into()))
        }
    }

    async fn authorize_template(
        &self,
        principal: &Principal,
        request_context: Option<&RequestContext>,
        _template_id: Uuid,
    ) -> Result<(), AppError> {
        if let (Principal::User { id }, Some(context)) = (principal, request_context) {
            assert_eq!(context.user_id, Some(*id));
        }
        self.observed.lock().expect("authorizer lock").preflights += 1;
        if self.allow_template {
            Ok(())
        } else {
            Err(AppError::Forbidden("template execution denied".into()))
        }
    }

    async fn validate_schedule_owner(&self, user: Uuid) -> Result<(), AppError> {
        self.observed
            .lock()
            .expect("authorizer lock")
            .owners
            .push(user);
        let active = if let Some(pool) = &self.owner_pool {
            sqlx::query_scalar::<_, bool>(
                "SELECT status = 'active' FROM identity_user WHERE id = $1",
            )
            .bind(user)
            .fetch_optional(pool)
            .await
            .map_err(|error| AppError::Validation(error.to_string()))?
            .unwrap_or(false)
        } else {
            self.allow_owner
        };
        if active {
            Ok(())
        } else {
            Err(AppError::Forbidden("owner inactive".into()))
        }
    }

    async fn authorize_launch(
        &self,
        principal: &Principal,
        request_context: Option<&RequestContext>,
        spec: &LaunchSpec,
    ) -> Result<LaunchAuthorizationSnapshot, AppError> {
        match principal {
            Principal::ServicePrincipal(_) => assert!(
                request_context.is_none(),
                "the delegated launch must not use the initiating user's policy"
            ),
            Principal::User { id } => {
                if let Some(context) = request_context {
                    assert_eq!(context.user_id, Some(*id));
                }
            }
        }
        self.observed
            .lock()
            .expect("authorizer lock")
            .launches
            .push((principal.clone(), spec.clone()));
        if !self.allow_launch {
            return Err(AppError::Forbidden("launch denied".into()));
        }
        if let Some((pool, target_set_id)) = &self.remove_members_on_authorize {
            sqlx::query("DELETE FROM playbook_target_set_member WHERE target_set_id = $1")
                .bind(target_set_id)
                .execute(pool)
                .await
                .map_err(|error| {
                    AppError::Validation(format!("test target-set mutation: {error}"))
                })?;
        }
        let mut env = serde_json::Map::new();
        for (name, id) in &spec.options.secret_refs {
            env.insert(
                name.clone(),
                json!({"secret_id": id, "key": format!("schedule-secret-{}", id.simple())}),
            );
        }
        let subject = match principal {
            Principal::ServicePrincipal(id) => format!("service_principal:{}", id.get()),
            Principal::User { id } => format!("user:{id}"),
        };
        Ok(LaunchAuthorizationSnapshot {
            secret_env: Some(
                json!({"decided_at": Utc::now().to_rfc3339(), "subject": subject, "env": env}),
            ),
            ssh_record_contexts: self.ssh_record_contexts.clone(),
        })
    }
}

struct Fixture {
    pool: PgPool,
    repo: Arc<SqlxPlaybookRepository>,
    runner: AnsibleRunnerClient,
    resolver: ExecutionImageResolver,
    environment_id: Uuid,
    template_id: Uuid,
    target_set_id: Uuid,
    schedule_id: Uuid,
    scheduled_for: DateTime<Utc>,
    delegator: Uuid,
    principal: Uuid,
    secret: Uuid,
    fixed_target: Uuid,
    fixed_source: Uuid,
}

impl Fixture {
    fn service(&self) -> PlaybookService<SqlxPlaybookRepository> {
        PlaybookService::new(self.repo.clone()).with_runner_client(self.runner.clone())
    }
}

async fn seed(native: bool) -> Result<Fixture, Box<dyn std::error::Error + Send + Sync>> {
    let resolver = ExecutionImageResolver::start().await?;
    let runner = AnsibleRunnerClient::new(
        resolver.base_url().to_string(),
        resolver.shared_secret().to_string(),
        std::time::Duration::from_secs(5),
    )?;
    let pool = common::build_test_db_pool().await?;
    let repo = Arc::new(SqlxPlaybookRepository::new(pool.clone()));
    let suffix = Uuid::now_v7().simple().to_string();
    let project = Uuid::now_v7();
    let revision = Uuid::now_v7();
    let environment = Uuid::now_v7();
    let template = Uuid::now_v7();
    let target_set = Uuid::now_v7();
    let (fixed_source, _) = common::seed_device(&pool, "schedule-fixed").await?;
    let fixed_target = fixed_source;
    let principal = Uuid::now_v7();
    let delegator = Uuid::now_v7();
    let secret = Uuid::now_v7();
    let schedule_id = Uuid::now_v7();
    let scheduled_for = Utc::now();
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
    sqlx::query("INSERT INTO identity_user (id, username, email, status, auth_source) VALUES ($1, $2, $3, 'active', 'local')")
        .bind(delegator).bind(format!("schedule-{suffix}")).bind(format!("schedule-{suffix}@test.local")).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO service_principal (id, name, slug, kind) VALUES ($1, $2, $3, 'playbook')",
    )
    .bind(principal)
    .bind(format!("schedule-{suffix}"))
    .bind(format!("schedule-{suffix}"))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO secrets_variable (id, key, is_masked, is_protected) VALUES ($1, $2, true, false)")
        .bind(secret).bind(format!("schedule-secret-{}", secret.simple())).execute(&pool).await?;
    sqlx::query("INSERT INTO playbook_project (id, name, source) VALUES ($1, $2, $3)")
        .bind(project)
        .bind(format!("schedule-project-{suffix}"))
        .bind(json!({"kind":"editable"}))
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO playbook_project_revision (revision_id, project_id, tree_sha256, entries) VALUES ($1, $2, $3, $4)")
        .bind(revision).bind(project).bind(digest).bind(serde_json::to_value(entries)?).execute(&pool).await?;
    sqlx::query("UPDATE playbook_project SET current_revision_id = $2 WHERE id = $1")
        .bind(project)
        .bind(revision)
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO playbook_execution_environment (id, name, image) VALUES ($1, $2, $3)")
        .bind(environment)
        .bind(format!("schedule-ee-{suffix}"))
        .bind(format!(
            "registry.example/ansible@sha256:{}",
            "a".repeat(64)
        ))
        .execute(&pool)
        .await?;
    // An empty target set makes accidental re-expansion visible: only the fixed
    // schedule snapshot can supply the managed target.
    sqlx::query("INSERT INTO playbook_target_set (id, name, mode) VALUES ($1, $2, 'static')")
        .bind(target_set)
        .bind(format!("schedule-targets-{suffix}"))
        .execute(&pool)
        .await?;
    let inventory = if native {
        json!({"kind":"native", "sources":["inventory.yml"], "ssh_record_id":null})
    } else {
        json!({"kind":"managed", "target_set_id":target_set})
    };
    let options = json!({"argv":[], "extra_vars":{}, "limit":null, "env":{}, "secret_refs":{"GRAD_TOKEN":secret}, "timeout_seconds":60});
    sqlx::query("INSERT INTO playbook_job_template (id, name, project_id, execution_environment_id, workdir, playbook_paths, revision_selection, inventory, options) VALUES ($1, $2, $3, $4, '.', ARRAY['site.yml'], $5, $6, $7)")
        .bind(template).bind(format!("schedule-template-{suffix}")).bind(project).bind(environment)
        .bind(json!({"kind":"fixed", "revision_id":revision})).bind(inventory).bind(options).execute(&pool).await?;
    let targets = if native {
        json!({"kind":"fixed", "targets":[]})
    } else {
        json!({"kind":"fixed", "targets":[{"hostname":"fixed-host", "target_id":fixed_target, "source_id":fixed_source}]})
    };
    sqlx::query("INSERT INTO playbook_schedule (id, template_id, targets, owner_user_id, name, cron_expression, timezone, misfire_policy, concurrency_policy, enabled, next_run_at) VALUES ($1, $2, $3, $4, $5, '0 3 * * *', 'UTC', 'fire_once', 'queue_pending', true, now() + interval '1 day')")
        .bind(schedule_id).bind(template).bind(targets).bind(delegator).bind(format!("schedule-{suffix}")).execute(&pool).await?;
    sqlx::query("INSERT INTO playbook_schedule_occurrence (schedule_id, scheduled_for, fired_at, created_at, updated_at) VALUES ($1, $2, $2, now(), now())")
        .bind(schedule_id).bind(scheduled_for).execute(&pool).await?;
    Ok(Fixture {
        pool,
        repo,
        runner,
        resolver,
        environment_id: environment,
        template_id: template,
        target_set_id: target_set,
        schedule_id,
        scheduled_for,
        delegator,
        principal,
        secret,
        fixed_target,
        fixed_source,
    })
}

async fn assert_no_runs(f: &Fixture) -> TestResult {
    let (groups, runs): (i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM playbook_run_group WHERE schedule_id = $1), (SELECT count(*) FROM playbook_run r JOIN playbook_run_group g ON g.id = r.run_group_id WHERE g.schedule_id = $1)")
        .bind(f.schedule_id).fetch_one(&f.pool).await?;
    assert_eq!((groups, runs), (0, 0));
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn denied_schedule_save_persists_nothing() -> TestResult {
    let f = seed(false).await?;
    let schedule = f.repo.get_schedule(f.schedule_id).await?.expect("schedule");
    let service = f
        .service()
        .with_launch_authorizer(Arc::new(ControlledAuthorizer::new(true, false)));
    let result = service
        .create_schedule(
            CreateScheduleInput {
                template_id: f.template_id,
                service_principal_id: None,
                targets: schedule.targets,
                overrides: None,
                name: "denied schedule".into(),
                cron_expression: "0 3 * * *".into(),
                timezone: None,
                misfire_policy: None,
                concurrency_policy: None,
                enabled: Some(false),
                next_run_at: None,
                metadata: None,
            },
            &manual_context(&f),
        )
        .await;
    assert!(matches!(result, Err(AppError::Forbidden(_))));
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playbook_schedule WHERE name = 'denied schedule'")
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn denied_launch_persists_nothing() -> TestResult {
    let f = seed(false).await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, false));
    let service = f.service().with_launch_authorizer(auth.clone());
    assert!(matches!(
        service
            .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_no_runs(&f).await?;
    let observed = auth.observed.lock().expect("authorizer lock");
    assert_eq!(observed.owners, [f.delegator]);
    assert_eq!(observed.launches.len(), 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn authorized_fire_preserves_identity_secret_refs_and_fixed_targets() -> TestResult {
    let f = seed(false).await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, true));
    let service = f.service().with_launch_authorizer(auth.clone());
    let created = service
        .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
        .await?;
    assert_eq!(created.run_group.service_principal_id, None);
    assert_eq!(created.run_group.requested_by_user_id, Some(f.delegator));
    assert_eq!(created.run_group.launch_spec.options.secret_refs.len(), 1);
    assert_eq!(
        created
            .run_group
            .launch_spec
            .options
            .secret_refs
            .get("GRAD_TOKEN"),
        Some(&f.secret)
    );
    assert_eq!(
        created.run_group.metadata["secret_env_authorization"]["env"]["GRAD_TOKEN"]["secret_id"],
        json!(f.secret)
    );
    assert_eq!(
        created.run_group.metadata["secret_env_authorization"]["subject"],
        json!(format!("user:{}", f.delegator))
    );
    assert_eq!(created.runs.len(), 1);
    let targets = &created.run_group.launch_spec.targets;
    assert_eq!(targets.len(), 1);
    assert_eq!(
        (
            targets[0].hostname.as_str(),
            targets[0].target_id,
            targets[0].source_id
        ),
        ("fixed-host", Some(f.fixed_target), Some(f.fixed_source))
    );
    let observed = auth.observed.lock().expect("authorizer lock");
    assert_eq!(observed.owners, [f.delegator]);
    assert_eq!(observed.launches.len(), 1);
    assert!(matches!(&observed.launches[0].0, Principal::User { id } if *id == f.delegator));
    assert_eq!(
        observed.launches[0].1.options.secret_refs.get("GRAD_TOKEN"),
        Some(&f.secret)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL migrated through 0069"]
async fn service_principal_launches_require_exact_delegation_and_live_identity() -> TestResult {
    let f = seed(true).await?;
    let context = manual_context(&f);
    let mut gate = ControlledAuthorizer::new(true, true);
    gate.usable_service_principal = Some(f.principal);
    let service = f.service().with_launch_authorizer(Arc::new(gate));
    let mut schedule_input = CreateScheduleInput {
        template_id: f.template_id,
        service_principal_id: Some(Uuid::now_v7()),
        targets: f
            .repo
            .get_schedule(f.schedule_id)
            .await?
            .expect("schedule")
            .targets,
        overrides: None,
        name: format!("SP schedule {}", f.schedule_id),
        cron_expression: "0 3 * * *".into(),
        timezone: None,
        misfire_policy: None,
        concurrency_policy: None,
        enabled: Some(true),
        next_run_at: Some(f.scheduled_for),
        metadata: None,
    };
    assert!(matches!(
        service
            .create_schedule(schedule_input.clone(), &context)
            .await,
        Err(AppError::Forbidden(_))
    ));
    schedule_input.service_principal_id = Some(f.principal);
    let schedule = service.create_schedule(schedule_input, &context).await?;
    assert_eq!(
        (schedule.owner_user_id, schedule.service_principal_id),
        (None, Some(f.principal))
    );
    assert_eq!(schedule.created_by_user_id, Some(f.delegator));
    sqlx::query("INSERT INTO playbook_schedule_occurrence (schedule_id, scheduled_for, fired_at, created_at, updated_at) VALUES ($1, $2, $2, now(), now())")
        .bind(schedule.id).bind(f.scheduled_for).execute(&f.pool).await?;
    let scheduled = service
        .create_scheduled_run_group(schedule.id, f.scheduled_for)
        .await?;
    assert_eq!(scheduled.run_group.requested_by_user_id, None);
    assert_eq!(scheduled.run_group.service_principal_id, Some(f.principal));
    assert!(
        service
            .create_scheduled_run_group(schedule.id, f.scheduled_for)
            .await
            .is_err()
    );

    let event = automation_lifecycle_event(
        "playbook.schedule.fired",
        &scheduled.run_group,
        None,
        AuditOutcome::Succeeded,
        AuditEmitterKind::Worker,
        scheduled.run_group.created_at,
    )?;
    assert_eq!(
        event.audit_context().delegated_principal.map(|p| p.id),
        Some(f.principal)
    );
    let event_id = event.id;
    AuditService::new(Arc::new(SqlxAuditRepository::new(f.pool.clone())))
        .record_event(event)
        .await?;
    let actor: (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT actor_user_id, actor_service_principal_id FROM audit_event WHERE id = $1",
    )
    .bind(event_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(actor, (None, Some(f.principal)));

    let launch = LaunchJobTemplateInput {
        service_principal_id: Some(f.principal),
        overrides: None,
        metadata: None,
        target_ids: None,
    };
    let mut token_context = context.clone();
    token_context.auth_method = "api_token".into();
    assert!(matches!(
        service
            .launch_job_template(f.template_id, launch.clone(), f.delegator, &token_context)
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_no_manual_runs(&f).await?;
    let manual = service
        .launch_job_template(f.template_id, launch.clone(), f.delegator, &context)
        .await?;
    assert_eq!(manual.run_group.requested_by_user_id, None);
    assert_eq!(manual.run_group.service_principal_id, Some(f.principal));
    assert!(manual.run_group.metadata.get("audit_actor_kind").is_none());
    assert!(matches!(
        service.resolve_run_principal(&manual.run_group).await?,
        Principal::ServicePrincipal(id) if id.get() == f.principal
    ));

    sqlx::query(
        "UPDATE service_principal SET status = 'revoked', revoked_at = now() WHERE id = $1",
    )
    .bind(f.principal)
    .execute(&f.pool)
    .await?;
    assert!(matches!(
        service.resolve_run_principal(&scheduled.run_group).await,
        Err(AppError::Forbidden(_))
    ));
    assert!(matches!(
        service
            .launch_job_template(f.template_id, launch, f.delegator, &context)
            .await,
        Err(AppError::Forbidden(_))
    ));
    let group_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playbook_run_group WHERE template_id = $1")
            .bind(f.template_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(group_count, 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL migrated through 0069"]
async fn playbook_service_principal_secret_binding_is_live_and_owner_exact() -> TestResult {
    let f = seed(true).await?;
    let principal = f
        .service()
        .load_validated_service_principal(f.principal)
        .await?;
    let secrets = SqlxSecretRepository::new(f.pool.clone());
    assert!(matches!(
        require_service_principal_secret_binding(&secrets, &principal, f.secret).await,
        Err(AppError::Forbidden(_))
    ));
    let mut binding = SecretUsageBinding {
        id: Uuid::now_v7(),
        consumer_type: SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE.into(),
        consumer_id: f.principal,
        field_key: "test-runtime-secret".into(),
        owner_scope_type: ResourceType::ServicePrincipal.as_str().into(),
        owner_scope_id: f.delegator,
        secret_id: f.secret,
    };
    secrets.upsert_usage_binding(binding.clone()).await?;
    assert!(matches!(
        require_service_principal_secret_binding(&secrets, &principal, f.secret).await,
        Err(AppError::Forbidden(_))
    ));
    binding.owner_scope_id = f.principal;
    let binding = secrets.upsert_usage_binding(binding).await?;
    require_service_principal_secret_binding(&secrets, &principal, f.secret).await?;
    assert!(matches!(
        require_service_principal_secret_binding(&secrets, &principal, Uuid::now_v7()).await,
        Err(AppError::Forbidden(_))
    ));
    assert!(secrets.delete_usage_binding(binding.id).await?);
    assert!(matches!(
        require_service_principal_secret_binding(&secrets, &principal, f.secret).await,
        Err(AppError::Forbidden(_))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL migrated through 0069 and Redis"]
async fn native_service_principal_launch_checks_exact_policy_and_live_binding() -> TestResult {
    let f = seed(true).await?;
    let state = common::build_test_app_state_with(|settings| {
        settings.ansible_runner.base_url = f.resolver.base_url().into();
        settings.ansible_runner.shared_secret = f.resolver.shared_secret().into();
    })
    .await?;
    let user = format!("user:{}", f.delegator);
    let sp = format!("service_principal:{}", f.principal);
    let prefix = format!("native-sp-{}", f.principal);
    for (label, subject, actions, resource_type, id, enabled) in [
        (
            "operator",
            &user,
            vec![Action::Execute],
            ResourceType::ServicePrincipal,
            f.principal,
            true,
        ),
        (
            "template",
            &sp,
            vec![Action::Execute, Action::ExecuteNative],
            ResourceType::PlaybookJobTemplate,
            f.template_id,
            false,
        ),
        (
            "secret",
            &sp,
            vec![Action::Execute, Action::DelegateCredentials],
            ResourceType::SecretVariable,
            f.secret,
            false,
        ),
    ] {
        let resource = if resource_type == ResourceType::ServicePrincipal {
            format!("service_principal:{id}")
        } else {
            id.to_string()
        };
        sqlx::query("INSERT INTO rbac_policy (name, effect, actions, resource_types, subjects, resources, enabled) VALUES ($1, 'allow', $2, $3, $4, $5, $6)")
            .bind(format!("{prefix}-{label}"))
            .bind(json!(actions))
            .bind(json!([resource_type]))
            .bind(json!([subject]))
            .bind(json!([resource]))
            .bind(enabled)
            .execute(&f.pool)
            .await?;
    }
    let context = manual_context(&f);
    let service = &state.services.playbooks;
    for id in [Uuid::now_v7(), f.principal] {
        let input = serde_json::from_value(json!({"service_principal_id": id}))?;
        assert!(matches!(
            service
                .launch_job_template(f.template_id, input, f.delegator, &context)
                .await,
            Err(AppError::Forbidden(_))
        ));
    }

    sqlx::query("UPDATE rbac_policy SET enabled = true WHERE name IN ($1, $2)")
        .bind(format!("{prefix}-template"))
        .bind(format!("{prefix}-secret"))
        .execute(&f.pool)
        .await?;
    let secrets = &state.repositories.secrets;
    secrets
        .upsert_usage_binding(SecretUsageBinding {
            id: Uuid::now_v7(),
            consumer_type: JOB_TEMPLATE_RUNTIME_ENV_CONSUMER_TYPE.into(),
            consumer_id: f.template_id,
            field_key: "GRAD_TOKEN".into(),
            owner_scope_type: ResourceType::PlaybookJobTemplate.as_str().into(),
            owner_scope_id: f.template_id,
            secret_id: f.secret,
        })
        .await?;
    let input: LaunchJobTemplateInput =
        serde_json::from_value(json!({"service_principal_id": f.principal}))?;
    assert!(matches!(
        service
            .launch_job_template(f.template_id, input.clone(), f.delegator, &context)
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_no_manual_runs(&f).await?;

    secrets
        .upsert_usage_binding(SecretUsageBinding {
            id: Uuid::now_v7(),
            consumer_type: SERVICE_PRINCIPAL_CREDENTIAL_CONSUMER_TYPE.into(),
            consumer_id: f.principal,
            field_key: "test-runtime-secret".into(),
            owner_scope_type: ResourceType::ServicePrincipal.as_str().into(),
            owner_scope_id: f.principal,
            secret_id: f.secret,
        })
        .await?;
    let created = service
        .launch_job_template(f.template_id, input, f.delegator, &context)
        .await?;
    assert_eq!(created.run_group.requested_by_user_id, None);
    assert_eq!(created.run_group.service_principal_id, Some(f.principal));
    assert!(created.runs.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn missing_authorizer_fails_closed() -> TestResult {
    let f = seed(false).await?;
    let service = f.service();
    assert!(matches!(
        service
            .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
            .await,
        Err(AppError::Config(_))
    ));
    assert_no_runs(&f).await
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn inactive_owner_denies_fire() -> TestResult {
    let f = seed(false).await?;
    sqlx::query("UPDATE identity_user SET status = 'inactive' WHERE id = $1")
        .bind(f.delegator)
        .execute(&f.pool)
        .await?;
    let mut controlled = ControlledAuthorizer::new(true, true);
    controlled.owner_pool = Some(f.pool.clone());
    let auth = Arc::new(controlled);
    let service = f.service().with_launch_authorizer(auth.clone());
    assert!(matches!(
        service
            .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_no_runs(&f).await?;
    assert!(
        auth.observed
            .lock()
            .expect("authorizer lock")
            .launches
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn deactivated_owner_stops_schedule_instead_of_retrying() -> TestResult {
    let f = seed(false).await?;
    sqlx::query("UPDATE identity_user SET status = 'inactive' WHERE id = $1")
        .bind(f.delegator)
        .execute(&f.pool)
        .await?;
    let mut controlled = ControlledAuthorizer::new(true, true);
    controlled.owner_pool = Some(f.pool.clone());
    let service = f.service().with_launch_authorizer(Arc::new(controlled));
    assert!(matches!(
        service
            .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_no_runs(&f).await?;
    // The scheduler stops the schedule after a permanent authority refusal
    // instead of leaving it enabled for the next cron tick.
    assert!(service.stop_schedule_for_owner_loss(f.schedule_id).await?);
    let schedule = f.repo.get_schedule(f.schedule_id).await?.expect("schedule");
    assert!(!schedule.enabled, "a stopped schedule must not fire again");
    assert_eq!(schedule.metadata["owner_migration_paused"], json!(true));
    assert_eq!(
        schedule.metadata["owner_migration_pause_reason"],
        json!("owner_access_revoked")
    );
    // The same occurrence is never retried and a repeated stop is a no-op.
    assert!(matches!(
        service
            .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert!(!service.stop_schedule_for_owner_loss(f.schedule_id).await?);
    assert_no_runs(&f).await?;
    Ok(())
}

async fn seed_managed_members(
    f: &Fixture,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    let (other, _) = common::seed_device(&f.pool, "manual-other").await?;
    for target_id in [f.fixed_target, other] {
        sqlx::query("INSERT INTO playbook_target_set_member (target_set_id, target_kind, target_id, source_kind, source_id) VALUES ($1, 'connection_target', $2, 'device', $2)")
            .bind(f.target_set_id).bind(target_id).execute(&f.pool).await?;
    }
    Ok(other)
}

fn manual_context(f: &Fixture) -> RequestContext {
    RequestContext::new(
        Some(f.delegator),
        "session".into(),
        None,
        format!("manual-selection-{}", Uuid::now_v7()),
        Default::default(),
    )
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn owned_status_exact_pat_and_live_deny_through_rest_and_mcp() -> TestResult {
    use axum::http::StatusCode;
    use piping_inventory_domain::access_control::domain::{Action, ResourceType};

    let resolver = ExecutionImageResolver::start().await?;
    let state = common::build_test_app_state_with(|settings| resolver.configure(settings)).await?;
    let app = piping_backend::app::build_router(state.clone());
    let f = seed(false).await?;
    seed_managed_members(&f).await?;
    sqlx::query(
        "UPDATE playbook_job_template SET options=jsonb_set(options,'{secret_refs}','{}') WHERE id=$1",
    )
    .bind(f.template_id)
    .execute(&f.pool)
    .await?;
    let username: String = sqlx::query_scalar("SELECT username FROM identity_user WHERE id=$1")
        .bind(f.delegator)
        .fetch_one(&f.pool)
        .await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(f.delegator).bind(common::TEST_ADMIN_USERNAME).execute(&f.pool).await?;
    let subject = json!([format!("user:{}", f.delegator)]);
    let template = format!("playbook_job_template:{}", f.template_id);
    let target = format!("connection_target:{}", f.fixed_target);
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow',$2,$3,$4,$5)")
        .bind(format!("wire-template-{}", f.delegator))
        .bind(json!([Action::Read, Action::Execute, Action::ExecuteNative]))
        .bind(json!([ResourceType::PlaybookJobTemplate])).bind(&subject).bind(json!([f.template_id.to_string()]))
        .execute(&f.pool).await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow',$2,$3,$4,$5)")
        .bind(format!("wire-target-{}", f.delegator))
        .bind(json!([Action::Connect, Action::DelegateCredentials]))
        .bind(json!([ResourceType::ConnectionTarget])).bind(&subject).bind(json!([target]))
        .execute(&f.pool).await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow',$2,$3,$4,$5)")
        .bind(format!("wire-target-set-{}", f.delegator)).bind(json!([Action::Read]))
        .bind(json!([ResourceType::PlaybookTargetSet])).bind(&subject)
        .bind(json!([f.target_set_id.to_string()])).execute(&f.pool).await?;
    let mut redis = state.redis.clone();
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let cookie = common::login_and_get_cookie(&app, &username, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or("dedicated user login failed")?;
    let scopes = json!([
        {"action":"read","resource_type":"playbook_job_template","resource_pattern":template},
        {"action":"execute","resource_type":"playbook_job_template","resource_pattern":f.template_id.to_string()},
        {"action":"execute_native","resource_type":"playbook_job_template","resource_pattern":f.template_id.to_string()},
        {"action":"read","resource_type":"playbook_target_set","resource_pattern":f.target_set_id.to_string()},
        {"action":"connect","resource_type":"connection_target","resource_pattern":target},
        {"action":"delegate_credentials","resource_type":"connection_target","resource_pattern":target}
    ]);
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&json!({"name":"owned-status-wire", "scopes":scopes}).to_string()),
        Some(&cookie),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "token creation failed with {status}"
    );
    let response: Value = serde_json::from_slice(&body)?;
    let token_id = response["id"]
        .as_str()
        .ok_or("token id missing")?
        .to_string();
    let token = response["token_value"]
        .as_str()
        .ok_or("token value missing")?;
    let launch = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"piping.playbooks.launch_job_template","arguments":{
        "path_params":{"id":f.template_id},"body":{"target_ids":[f.fixed_target]}}}});
    let (status, body) = common::request_with_auth(
        &app,
        "POST",
        "/api/v1/mcp",
        Some(&launch.to_string()),
        None,
        Some(token),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let launch_response: Value = serde_json::from_slice(&body)?;
    let result = &launch_response["result"]["structuredContent"];
    assert_eq!(result["status"], 201, "launch was not queued");
    let created = &result["body"];
    let group_id: Uuid = serde_json::from_value(created["run_group"]["id"].clone())?;
    assert_eq!(created["run_group"]["total_runs"], 1);
    let (owner, initiator, principal, trigger): (Option<Uuid>, Option<Uuid>, Option<Uuid>, String) =
        sqlx::query_as("SELECT requested_by_user_id, requested_by_api_token_id, service_principal_id, trigger_kind FROM playbook_run_group WHERE id=$1")
            .bind(group_id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        (owner, initiator, principal, trigger.as_str()),
        (
            Some(f.delegator),
            Some(Uuid::parse_str(&token_id)?),
            None,
            "manual"
        )
    );
    let uri = format!(
        "/api/v1/playbooks/job-templates/{}/run-groups/{}/status",
        f.template_id, group_id
    );
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"piping.playbooks.get_owned_run_status","arguments":{
        "path_params":{"id":f.template_id,"group_id":group_id}}}});
    let call_text = call.to_string();
    let endpoint_call = |operation_id: &str, path_params: Value| {
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"piping.rest.call_endpoint","arguments":{
                "operation_id":operation_id,"path_params":path_params}}})
    };
    let alias_call = endpoint_call(
        "playbooks.job_templates.run_status",
        json!({"id":f.template_id.to_string().to_ascii_uppercase(),"group_id":group_id}),
    )
    .to_string();
    let request_mcp = |call: String| {
        let app = &app;
        async move {
            common::request_with_auth(app, "POST", "/api/v1/mcp", Some(&call), None, Some(token))
                .await
        }
    };
    let rest = || common::request_with_auth(&app, "GET", &uri, None, None, Some(token));
    let mcp = || request_mcp(call_text.clone());
    let (status, body) = rest().await?;
    assert_eq!(status, StatusCode::OK, "REST owned status: {status}");
    let value: Value = serde_json::from_slice(&body)?;
    let expected = json!({"group_id":group_id,"status":"queued"});
    assert_eq!(value, expected);
    for request in [&call_text, &alias_call] {
        let (status, body) = request_mcp(request.to_string()).await?;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_slice(&body)?;
        assert_eq!(
            value["result"]["isError"], false,
            "MCP owned status: {value}"
        );
        assert_eq!(value["result"]["structuredContent"]["body"], expected);
    }
    let foreign_template = Uuid::new_v4();
    let mut named_out_of_scope = call.clone();
    named_out_of_scope["params"]["arguments"]["path_params"]["id"] = json!(foreign_template);
    for (case, denied, code) in [
        ("named status", named_out_of_scope, "TOKEN_SCOPE_DENIED"),
        (
            "generic status",
            endpoint_call(
                "playbooks.job_templates.run_status",
                json!({"id":foreign_template,"group_id":group_id}),
            ),
            "TOKEN_SCOPE_DENIED",
        ),
        // The generic tool's scope-filtered operation enum excludes both legacy
        // endpoints before dispatch.
        (
            "group collection",
            endpoint_call("playbooks.run_groups.list", json!({})),
            "INVALID_ARGUMENTS",
        ),
        (
            "full group detail",
            endpoint_call("playbooks.run_groups.get", json!({"id":group_id})),
            "INVALID_ARGUMENTS",
        ),
    ] {
        let (status, body) = request_mcp(denied.to_string()).await?;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_slice(&body)?;
        assert_eq!(value["result"]["isError"], true, "{case}");
        let error = &value["result"]["structuredContent"];
        assert_eq!(error["code"], code, "{case}: {error}");
        if code == "INVALID_ARGUMENTS" {
            assert_eq!(
                error["message"], "$.operation_id must be one of the schema enum values",
                "{case}: operation is absent from the PAT catalog"
            );
        }
    }
    for path in [
        "/api/v1/playbooks/run-groups".to_string(),
        format!("/api/v1/playbooks/run-groups/{group_id}"),
    ] {
        let (status, _) =
            common::request_with_auth(&app, "GET", &path, None, None, Some(token)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // An admin deny commits even when the write never invalidated the policy
    // cache, so the status view must read live rows rather than the cached allow.
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'deny',$2,$3,$4,$5)")
        .bind(format!("wire-stale-deny-{}", f.delegator)).bind(json!([Action::ExecuteNative]))
        .bind(json!([ResourceType::PlaybookJobTemplate])).bind(&subject).bind(json!([template]))
        .execute(&f.pool).await?;
    let (status, _) = rest().await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a deny written without a cache invalidation refuses the status view"
    );
    for request in [&call_text, &alias_call] {
        let (status, body) = request_mcp(request.to_string()).await?;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_slice(&body)?;
        assert_eq!(
            value["result"]["structuredContent"]["status"], 403,
            "MCP fresh deny: {value}"
        );
    }
    sqlx::query("UPDATE rbac_policy SET enabled=false WHERE name=$1")
        .bind(format!("wire-stale-deny-{}", f.delegator))
        .execute(&f.pool)
        .await?;
    assert_eq!(
        rest().await?.0,
        StatusCode::OK,
        "a live disable applies without a cache invalidation"
    );
    // Neither target action may be granted by a policy set that holds only the
    // other one: the status view reads the pair from one snapshot.
    sqlx::query("UPDATE rbac_policy SET actions=$2 WHERE name=$1")
        .bind(format!("wire-target-{}", f.delegator))
        .bind(json!([Action::Connect]))
        .execute(&f.pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(
        rest().await?.0,
        StatusCode::FORBIDDEN,
        "connect without delegate_credentials cannot grant the view"
    );
    let (status, body) = request_mcp(alias_call.clone()).await?;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        value["result"]["structuredContent"]["status"], 403,
        "MCP must check current target grants: {value}"
    );
    sqlx::query("UPDATE rbac_policy SET actions=$2 WHERE name=$1")
        .bind(format!("wire-target-{}", f.delegator))
        .bind(json!([Action::Connect, Action::DelegateCredentials]))
        .execute(&f.pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(
        rest().await?.0,
        StatusCode::OK,
        "both target grants restored"
    );

    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'deny',$2,$3,$4,$5)")
        .bind(format!("wire-deny-{}", f.delegator)).bind(json!([Action::ExecuteNative]))
        .bind(json!([ResourceType::PlaybookJobTemplate])).bind(&subject).bind(json!([template]))
        .execute(&f.pool).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let (status, _) = rest().await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = mcp().await?;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        value["result"]["structuredContent"]["status"], 403,
        "MCP deny: {value}"
    );
    let read_uri = format!("/api/v1/playbooks/job-templates/{}", f.template_id);
    let (status, _) = common::request(&app, "GET", &read_uri, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "template Read remains allowed");
    sqlx::query("UPDATE rbac_policy SET enabled=false WHERE name=$1")
        .bind(format!("wire-deny-{}", f.delegator))
        .execute(&f.pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(rest().await?.0, StatusCode::OK);
    sqlx::query("UPDATE rbac_policy SET resources=$2 WHERE name=$1")
        .bind(format!("wire-template-{}", f.delegator))
        .bind(json!([template]))
        .execute(&f.pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(
        rest().await?.0,
        StatusCode::FORBIDDEN,
        "qualified-only allow cannot grant status"
    );
    sqlx::query("UPDATE rbac_policy SET resources=$2 WHERE name=$1")
        .bind(format!("wire-template-{}", f.delegator))
        .bind(json!([f.template_id.to_string()]))
        .execute(&f.pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'deny',$2,$3,$4,$5)")
        .bind(format!("wire-regex-deny-{}", f.delegator))
        .bind(json!([Action::Read]))
        .bind(json!([ResourceType::PlaybookJobTemplate]))
        .bind(&subject)
        .bind(json!([format!("re:{}", f.template_id)]))
        .execute(&f.pool).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let (status, _) = common::request(&app, "GET", &read_uri, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "UUID-only regex Read deny");
    assert_eq!(rest().await?.0, StatusCode::FORBIDDEN);
    let (status, body) = mcp().await?;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body)?;
    assert!(
        value["result"]["isError"] == true || value["result"]["structuredContent"]["status"] == 403
    );
    sqlx::query("UPDATE rbac_policy SET enabled=false WHERE name=$1")
        .bind(format!("wire-regex-deny-{}", f.delegator))
        .execute(&f.pool)
        .await?;
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources,constraints) VALUES ($1,'deny',$2,$3,$4,'[]',$5)")
        .bind(format!("wire-conditional-{}", f.delegator)).bind(json!([Action::Read]))
        .bind(json!([ResourceType::PlaybookJobTemplate])).bind(&subject)
        .bind(json!({"resource":{"id":"unrelated"}})).execute(&f.pool).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(
        rest().await?.0,
        StatusCode::FORBIDDEN,
        "conditional policy refuses status"
    );
    let (status, body) = mcp().await?;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body)?;
    assert!(
        value["result"]["isError"] == true || value["result"]["structuredContent"]["status"] == 403
    );
    sqlx::query("UPDATE rbac_policy SET enabled=false WHERE name=$1")
        .bind(format!("wire-conditional-{}", f.delegator))
        .execute(&f.pool)
        .await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    assert_eq!(rest().await?.0, StatusCode::OK);
    // A deny removed from the database must stop applying at once. The shared
    // policy cache still holds it, so the MCP precheck must not answer from that
    // cache: the REST owner reads live rows.
    sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'deny',$2,$3,$4,$5)")
        .bind(format!("wire-cache-deny-{}", f.delegator)).bind(json!([Action::Read]))
        .bind(json!([ResourceType::PlaybookJobTemplate])).bind(&subject)
        .bind(json!([f.template_id.to_string()]))
        .execute(&f.pool).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut redis)
        .await?;
    let (status, _) = common::request(&app, "GET", &read_uri, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "cache warmed with the deny");
    assert_eq!(rest().await?.0, StatusCode::FORBIDDEN, "fresh deny");
    sqlx::query("DELETE FROM rbac_policy WHERE name=$1")
        .bind(format!("wire-cache-deny-{}", f.delegator))
        .execute(&f.pool)
        .await?;
    assert_eq!(
        rest().await?.0,
        StatusCode::OK,
        "a removed deny stops applying"
    );
    let (status, body) = mcp().await?;
    assert_eq!(status, StatusCode::OK);
    let value: Value = serde_json::from_slice(&body)?;
    assert_eq!(
        value["result"]["isError"], false,
        "MCP precheck must not answer from the stale policy cache: {value}"
    );
    assert_eq!(value["result"]["structuredContent"]["body"], expected);
    // A revoked token closes the view even though the owner's grants remain.
    let revoke_uri = format!("/api/v1/user/settings/api-tokens/{token_id}/revoke");
    let (status, _) = common::request(&app, "POST", &revoke_uri, None, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK, "token revoke failed with {status}");
    assert_eq!(rest().await?.0, StatusCode::UNAUTHORIZED);
    assert_eq!(mcp().await?.0, StatusCode::UNAUTHORIZED);
    assert_eq!(request_mcp(alias_call).await?.0, StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0071"]
async fn owned_status_is_bound_to_original_user_token_template_and_current_authority() -> TestResult
{
    let f = seed(false).await?;
    seed_managed_members(&f).await?;
    let authorizer = Arc::new(ControlledAuthorizer::new(true, true));
    let service = f.service().with_launch_authorizer(authorizer);
    let mut context = manual_context(&f);
    context.auth_method = "api_token".into();
    let token_id = Uuid::new_v4();
    context.api_token_id = Some(token_id.to_string());
    let created = service
        .launch_job_template(
            f.template_id,
            LaunchJobTemplateInput {
                overrides: None,
                service_principal_id: None,
                metadata: None,
                target_ids: Some(vec![f.fixed_target]),
            },
            f.delegator,
            &context,
        )
        .await?;
    let group_id = created.run_group.id;
    assert!(
        service
            .owned_run_status(f.template_id, group_id, &context)
            .await?
            .is_some()
    );
    assert!(
        service
            .owned_run_status(Uuid::new_v4(), group_id, &context)
            .await?
            .is_none()
    );
    assert!(
        service
            .owned_run_status(f.template_id, Uuid::new_v4(), &context)
            .await?
            .is_none()
    );
    let mut foreign = context.clone();
    foreign.api_token_id = Some(Uuid::new_v4().to_string());
    assert!(
        service
            .owned_run_status(f.template_id, group_id, &foreign)
            .await?
            .is_none()
    );
    foreign = context.clone();
    foreign.user_id = Some(Uuid::new_v4());
    assert!(
        service
            .owned_run_status(f.template_id, group_id, &foreign)
            .await?
            .is_none()
    );
    let denied = f
        .service()
        .with_launch_authorizer(Arc::new(ControlledAuthorizer::new(true, false)));
    assert!(matches!(
        denied
            .owned_run_status(f.template_id, group_id, &context)
            .await,
        Err(AppError::Forbidden(_))
    ));
    sqlx::query("UPDATE playbook_run_group SET requested_by_api_token_id = NULL WHERE id = $1")
        .bind(group_id)
        .execute(&f.pool)
        .await?;
    assert!(
        service
            .owned_run_status(f.template_id, group_id, &context)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn launch_persists_request_correlation_and_pat_initiator() -> TestResult {
    let f = seed(true).await?;
    let service = f
        .service()
        .with_launch_authorizer(Arc::new(ControlledAuthorizer::new(true, true)));
    let request_id = Uuid::now_v7();
    let mut context = manual_context(&f);
    context.correlation_id = request_id.to_string();
    context.auth_method = "api_token".into();
    context.api_token_id = Some(Uuid::now_v7().to_string());
    let created = service
        .launch_job_template(
            f.template_id,
            LaunchJobTemplateInput {
                overrides: None,
                service_principal_id: None,
                metadata: None,
                target_ids: None,
            },
            f.delegator,
            &context,
        )
        .await?;
    let stored = f
        .repo
        .get_run_group_with_runs(created.run_group.id, 1)
        .await?
        .expect("persisted group");
    let event = automation_lifecycle_event(
        "playbook.run_group.created",
        &stored.run_group,
        None,
        AuditOutcome::Unknown,
        AuditEmitterKind::Api,
        stored.run_group.created_at,
    )?;
    assert_eq!(event.actor_id, Some(f.delegator));
    assert_eq!(event.actor_kind, "api_token");
    assert_eq!(
        event.audit_context().correlation.request_id,
        Some(request_id)
    );
    assert_eq!(
        event.audit_context().correlation.run_group_id,
        Some(created.run_group.id)
    );
    assert!(event.audit_context().delegated_principal.is_none());
    let forged = service
        .launch_job_template(
            f.template_id,
            LaunchJobTemplateInput {
                overrides: None,
                service_principal_id: None,
                metadata: Some(json!({"audit_context": event.audit_context()})),
                target_ids: None,
            },
            f.delegator,
            &context,
        )
        .await;
    assert!(matches!(forged, Err(AppError::Validation(_))));
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn launch_persists_only_authorizer_ssh_record_contexts() -> TestResult {
    let f = seed(true).await?;
    let authorized = [Uuid::now_v7(), Uuid::now_v7()];
    let forged = Uuid::now_v7();
    for contexts in [authorized.to_vec(), Vec::new()] {
        let mut gate = ControlledAuthorizer::new(true, true);
        gate.ssh_record_contexts = contexts.clone();
        let gate = Arc::new(gate);
        let service = f.service().with_launch_authorizer(gate.clone());
        let created = service
            .launch_job_template(
                f.template_id,
                LaunchJobTemplateInput {
                    overrides: None,
                    service_principal_id: None,
                    metadata: Some(json!({"ssh_record_contexts": [forged]})),
                    target_ids: None,
                },
                f.delegator,
                &manual_context(&f),
            )
            .await?;
        let persisted: Value =
            sqlx::query_scalar("SELECT metadata FROM playbook_run_group WHERE id = $1")
                .bind(created.run_group.id)
                .fetch_one(&f.pool)
                .await?;
        assert_eq!(persisted["ssh_record_contexts"], json!(contexts));
        assert_eq!(created.run_group.metadata, persisted);
        assert_eq!(
            persisted["secret_env_authorization"]["env"]["GRAD_TOKEN"]["secret_id"],
            json!(f.secret)
        );
        assert_eq!(
            gate.observed
                .lock()
                .expect("authorizer lock")
                .launches
                .len(),
            1
        );
    }
    Ok(())
}

async fn assert_no_manual_runs(f: &Fixture) -> TestResult {
    let (groups, runs): (i64, i64) = sqlx::query_as(
        "WITH manual AS (SELECT id FROM playbook_run_group WHERE template_id=$1 AND trigger_kind='manual') \
         SELECT (SELECT count(*) FROM manual), (SELECT count(*) FROM playbook_run r JOIN manual m ON m.id=r.run_group_id)",
    )
    .bind(f.template_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!((groups, runs), (0, 0));
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn template_denial_precedes_image_resolution() -> TestResult {
    let f = seed(true).await?;
    let mut gate = ControlledAuthorizer::new(true, true);
    gate.allow_template = false;
    let service = f.service().with_launch_authorizer(Arc::new(gate));
    let input = serde_json::from_value::<LaunchJobTemplateInput>(json!({}))?;
    assert!(matches!(
        service
            .launch_job_template(f.template_id, input, f.delegator, &manual_context(&f))
            .await,
        Err(AppError::Forbidden(_))
    ));
    assert_eq!(f.resolver.request_count(), 0);
    assert_no_manual_runs(&f).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn resolver_failure_or_mismatched_pair_creates_no_run() -> TestResult {
    let f = seed(true).await?;
    let service = f
        .service()
        .with_launch_authorizer(Arc::new(ControlledAuthorizer::new(true, true)));
    let schedule = f.repo.get_schedule(f.schedule_id).await?.expect("schedule");
    for mismatch in [false, true] {
        f.resolver.set_unavailable(!mismatch);
        f.resolver.set_mismatch(mismatch);
        let input = serde_json::from_value::<LaunchJobTemplateInput>(json!({}))?;
        assert!(
            service
                .launch_job_template(f.template_id, input, f.delegator, &manual_context(&f))
                .await
                .is_err()
        );
        assert_no_manual_runs(&f).await?;
        assert!(
            service
                .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
                .await
                .is_err()
        );
        assert_no_runs(&f).await?;
        let schedule_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM playbook_schedule WHERE template_id = $1")
                .bind(f.template_id)
                .fetch_one(&f.pool)
                .await?;
        assert!(
            service
                .create_schedule(
                    CreateScheduleInput {
                        template_id: f.template_id,
                        service_principal_id: None,
                        targets: schedule.targets.clone(),
                        overrides: None,
                        name: "resolver failure".into(),
                        cron_expression: "0 3 * * *".into(),
                        timezone: None,
                        misfire_policy: None,
                        concurrency_policy: None,
                        enabled: Some(false),
                        next_run_at: None,
                        metadata: None,
                    },
                    &manual_context(&f),
                )
                .await
                .is_err()
        );
        let after: i64 =
            sqlx::query_scalar("SELECT count(*) FROM playbook_schedule WHERE template_id = $1")
                .bind(f.template_id)
                .fetch_one(&f.pool)
                .await?;
        assert_eq!(after, schedule_count);
    }
    assert_eq!(f.resolver.request_count(), 6);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn manual_and_scheduled_freeze_each_resolution_without_rewriting_prior_run() -> TestResult {
    let f = seed(true).await?;
    sqlx::query("UPDATE playbook_execution_environment SET image = $2 WHERE id = $1")
        .bind(f.environment_id)
        .bind("registry.example/ansible:stable")
        .execute(&f.pool)
        .await?;
    let service = f
        .service()
        .with_launch_authorizer(Arc::new(ControlledAuthorizer::new(true, true)));
    let input = serde_json::from_value::<LaunchJobTemplateInput>(json!({}))?;
    let manual = service
        .launch_job_template(f.template_id, input, f.delegator, &manual_context(&f))
        .await?;
    assert_eq!(
        manual.run_group.launch_spec.image,
        "registry.example/ansible"
    );
    assert_eq!(
        manual.run_group.launch_spec.image_digest,
        format!("sha256:{}", "a".repeat(64))
    );
    f.resolver
        .set_manifest_digest(format!("sha256:{}", "b".repeat(64)));
    let scheduled = service
        .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
        .await?;
    assert_eq!(
        scheduled.run_group.launch_spec.image_digest,
        format!("sha256:{}", "b".repeat(64))
    );
    let stored: Value =
        sqlx::query_scalar("SELECT launch_spec FROM playbook_run_group WHERE id = $1")
            .bind(manual.run_group.id)
            .fetch_one(&f.pool)
            .await?;
    assert_eq!(
        stored["image_digest"],
        json!(format!("sha256:{}", "a".repeat(64)))
    );
    assert_eq!(f.resolver.request_count(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn manual_selection_authorizes_and_persists_only_selected_snapshot() -> TestResult {
    let f = seed(false).await?;
    let selected = seed_managed_members(&f).await?;
    let mut authorizer = ControlledAuthorizer::new(true, true);
    // Mutation after authorization makes a second target-set resolution fail.
    // The persisted spec must remain exactly what the authorizer received.
    authorizer.remove_members_on_authorize = Some((f.pool.clone(), f.target_set_id));
    let auth = Arc::new(authorizer);
    let service = f.service().with_launch_authorizer(auth.clone());
    let created = service
        .launch_job_template(
            f.template_id,
            LaunchJobTemplateInput {
                overrides: None,
                service_principal_id: None,
                metadata: None,
                target_ids: Some(vec![selected]),
            },
            f.delegator,
            &manual_context(&f),
        )
        .await?;
    assert_eq!(created.runs.len(), 1);
    assert_eq!(created.runs[0].target_id, Some(selected));
    assert_eq!(created.run_group.requested_by_user_id, Some(f.delegator));
    assert_eq!(created.run_group.service_principal_id, None);
    let stored: Value =
        sqlx::query_scalar("SELECT launch_spec FROM playbook_run_group WHERE id = $1")
            .bind(created.run_group.id)
            .fetch_one(&f.pool)
            .await?;
    let persisted_targets: Vec<Option<Uuid>> =
        sqlx::query_scalar("SELECT target_id FROM playbook_run WHERE run_group_id = $1")
            .bind(created.run_group.id)
            .fetch_all(&f.pool)
            .await?;
    assert_eq!(persisted_targets, vec![Some(selected)]);
    let members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM playbook_target_set_member WHERE target_set_id = $1",
    )
    .bind(f.target_set_id)
    .fetch_one(&f.pool)
    .await?;
    assert_eq!(members, 0);
    let observed = auth.observed.lock().expect("authorizer lock");
    assert!(observed.owners.is_empty());
    assert_eq!(observed.launches.len(), 1);
    assert!(matches!(
        &observed.launches[0].0,
        Principal::User { id } if *id == f.delegator
    ));
    let spec = &observed.launches[0].1;
    assert_eq!(spec.targets.len(), 1);
    assert_eq!(spec.targets[0].target_id, Some(selected));
    assert_eq!(stored, serde_json::to_value(spec)?);
    assert_eq!(
        stored,
        serde_json::to_value(&created.run_group.launch_spec)?
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn manual_selection_absent_keeps_the_resolved_template_membership() -> TestResult {
    let f = seed(false).await?;
    let other = seed_managed_members(&f).await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, true));
    let service = f.service().with_launch_authorizer(auth.clone());
    let input = serde_json::from_value::<LaunchJobTemplateInput>(json!({}))?;
    let created = service
        .launch_job_template(f.template_id, input, f.delegator, &manual_context(&f))
        .await?;
    let mut ids: Vec<_> = created
        .runs
        .iter()
        .filter_map(|run| run.target_id)
        .collect();
    ids.sort_unstable();
    let mut expected = vec![f.fixed_target, other];
    expected.sort_unstable();
    assert_eq!(ids, expected);
    assert_eq!(
        auth.observed.lock().expect("authorizer lock").launches[0]
            .1
            .targets
            .len(),
        2
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn manual_selection_rejects_empty_duplicate_foreign_and_nonexistent_ids() -> TestResult {
    let f = seed(false).await?;
    let selected = seed_managed_members(&f).await?;
    let (foreign, _) = common::seed_device(&f.pool, "manual-outside-set").await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, true));
    let service = f.service().with_launch_authorizer(auth.clone());
    for ids in [
        vec![],
        vec![selected, selected],
        vec![selected, foreign],
        vec![Uuid::now_v7()],
        vec![Uuid::nil()],
    ] {
        let result = service
            .launch_job_template(
                f.template_id,
                LaunchJobTemplateInput {
                    overrides: None,
                    service_principal_id: None,
                    metadata: None,
                    target_ids: Some(ids),
                },
                f.delegator,
                &manual_context(&f),
            )
            .await;
        assert!(matches!(result, Err(AppError::Validation(_))));
        assert_no_manual_runs(&f).await?;
    }
    assert!(
        auth.observed
            .lock()
            .expect("authorizer lock")
            .launches
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn manual_selection_is_rejected_for_native_inventory_without_persistence() -> TestResult {
    let f = seed(true).await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, true));
    let service = f.service().with_launch_authorizer(auth.clone());
    for ids in [vec![], vec![f.fixed_target]] {
        let result = service
            .launch_job_template(
                f.template_id,
                LaunchJobTemplateInput {
                    overrides: None,
                    service_principal_id: None,
                    metadata: None,
                    target_ids: Some(ids),
                },
                f.delegator,
                &manual_context(&f),
            )
            .await;
        assert!(matches!(result, Err(AppError::Validation(_))));
        assert_no_manual_runs(&f).await?;
    }
    assert!(
        auth.observed
            .lock()
            .expect("authorizer lock")
            .launches
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn manual_selection_still_requires_authorization_of_the_reduced_spec() -> TestResult {
    let f = seed(false).await?;
    let selected = seed_managed_members(&f).await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, false));
    let service = f.service().with_launch_authorizer(auth.clone());
    let result = service
        .launch_job_template(
            f.template_id,
            LaunchJobTemplateInput {
                overrides: None,
                service_principal_id: None,
                metadata: None,
                target_ids: Some(vec![selected]),
            },
            f.delegator,
            &manual_context(&f),
        )
        .await;
    assert!(matches!(result, Err(AppError::Forbidden(_))));
    assert_no_manual_runs(&f).await?;
    let observed = auth.observed.lock().expect("authorizer lock");
    assert_eq!(observed.launches.len(), 1);
    assert_eq!(observed.launches[0].1.targets.len(), 1);
    assert_eq!(observed.launches[0].1.targets[0].target_id, Some(selected));
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database migrated through schema 0016"]
async fn native_inventory_authorizes_and_persists_zero_hosts() -> TestResult {
    let f = seed(true).await?;
    let auth = Arc::new(ControlledAuthorizer::new(true, true));
    let service = f.service().with_launch_authorizer(auth.clone());
    let created = service
        .create_scheduled_run_group(f.schedule_id, f.scheduled_for)
        .await?;
    assert!(created.runs.is_empty());
    assert!(created.run_group.launch_spec.targets.is_empty());
    assert_eq!(created.run_group.total_runs, 0);
    assert_eq!(
        created
            .run_group
            .launch_spec
            .options
            .secret_refs
            .get("GRAD_TOKEN"),
        Some(&f.secret)
    );
    assert_eq!(
        auth.observed
            .lock()
            .expect("authorizer lock")
            .launches
            .len(),
        1
    );
    Ok(())
}
