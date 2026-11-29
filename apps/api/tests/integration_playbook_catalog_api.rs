//! REST proof for the builtin catalog lookup: the endpoint is behind the normal
//! job-template read permission, and startup seeding is visible through it.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::path::Path;

use axum::http::StatusCode;
use common::execution_image_resolver::ExecutionImageResolver;
use piping_backend::contexts::playbooks::application::CreateProjectInput;
use piping_backend::contexts::playbooks::application::catalog_loader::load_system_catalog as load_catalog_with_owner;
use piping_backend::contexts::playbooks::domain::{ProjectSource, job_id, project_id};
use piping_backend::contexts::playbooks::infrastructure::persistence::PlaybookRepository;
use piping_backend::contexts::playbooks::infrastructure::persistence::SqlxPlaybookRepository;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn load_system_catalog(
    root: &Path,
    environment: Option<Uuid>,
    repository: &dyn piping_backend::contexts::playbooks::infrastructure::persistence::PlaybookRepository,
) -> Result<
    piping_backend::contexts::playbooks::domain::LoadedSystemCatalog,
    piping_inventory_domain::errors::AppError,
> {
    load_catalog_with_owner(root, environment, repository, None).await
}

fn shipped_catalog() -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../ansible/playbooks")
        .to_string_lossy()
        .into_owned()
}

/// Boot the isolated HTTP harness with a loopback execution-image resolver that
/// lives as long as the returned value. A launch resolves the template's
/// execution environment through that contract before it persists a run group,
/// so an authorization suite must not depend on an unreachable default runner;
/// returning the resolver keeps its listener bound for the app's whole lifetime.
async fn harness_with_image_resolver(
    configure: impl FnOnce(&mut piping_inventory_domain::config::Settings),
) -> TestResult<(isolated_app::Harness, ExecutionImageResolver)> {
    let resolver = ExecutionImageResolver::start().await?;
    let harness = isolated_app::harness_with("playbook_catalog_api", 15, |settings| {
        resolver.configure(settings);
        configure(settings);
    })
    .await?;
    Ok((harness, resolver))
}

fn copy_catalog(source: &Path, destination: &Path) -> TestResult {
    std::fs::create_dir_all(destination)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_catalog(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

async fn group_and_run_counts(pool: &sqlx::PgPool, template: Uuid) -> TestResult<(i64, i64)> {
    let groups =
        sqlx::query_scalar("SELECT count(*) FROM playbook_run_group WHERE template_id = $1")
            .bind(template)
            .fetch_one(pool)
            .await?;
    let runs = sqlx::query_scalar("SELECT count(*) FROM playbook_run r JOIN playbook_run_group g ON g.id = r.run_group_id WHERE g.template_id = $1")
        .bind(template).fetch_one(pool).await?;
    Ok((groups, runs))
}

async fn insert_inventory_vm(pool: &sqlx::PgPool, name: &str, address: &str) -> TestResult<Uuid> {
    let vm = Uuid::now_v7();
    let interface = Uuid::now_v7();
    let ip = Uuid::now_v7();
    sqlx::query("INSERT INTO virtualization_virtualmachine (id, custom_field_data, name, status, comments, description, interface_count, virtual_disk_count, serial, start_on_boot) VALUES ($1,'{}',$2,'active','','',1,0,'','enabled')")
        .bind(vm).bind(name).execute(pool).await?;
    sqlx::query("INSERT INTO virtualization_vminterface (id,custom_field_data,virtual_machine_id,name,_name,enabled,description) VALUES ($1,'{}',$2,'eth0','eth0',true,'')")
        .bind(interface).bind(vm).execute(pool).await?;
    sqlx::query("INSERT INTO ipam_ipaddress (id,custom_field_data,address,status,dns_name,description,comments,assigned_object_id,assigned_object_type_id) VALUES ($1,'{}',$2::inet,'active','','','',$3,(SELECT id FROM inventory_content_type WHERE app_label='virtualization' AND model='vminterface'))")
        .bind(ip).bind(address).bind(interface).execute(pool).await?;
    sqlx::query("UPDATE virtualization_virtualmachine SET primary_ip4_id = $2 WHERE id = $1")
        .bind(vm)
        .bind(ip)
        .execute(pool)
        .await?;
    Ok(vm)
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis for the isolated HTTP harness"]
async fn inventory_enable_requires_admin_only_on_disabled_transition() -> TestResult {
    use piping_backend::contexts::playbooks::domain::catalog::inventory_schedule_id;
    use piping_inventory_domain::access_control::domain::{Action, ResourceType};
    let ee = Uuid::parse_str("00000000-0000-7000-8000-000000000301")?;
    let (harness, _resolver) = harness_with_image_resolver(|settings| {
        settings.playbook_runtime.catalog_path = Some(shipped_catalog());
        settings.playbook_runtime.default_execution_environment_id = Some(ee);
        settings.auth.local_admin_password = Some(common::TEST_ADMIN_PASSWORD.to_string());
    })
    .await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let user = Uuid::now_v7();
        let username = format!("inventory-editor-{}", user.simple());
        sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
            .bind(user).bind(&username).bind(format!("{username}@example.invalid")).execute(pool).await?;
        sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
            .bind(user).bind(common::TEST_ADMIN_USERNAME).execute(pool).await?;
        sqlx::query("INSERT INTO rbac_policy (name,effect,actions,resource_types,subjects,resources) VALUES ($1,'allow',$2,$3,$4,'[]')")
            .bind(format!("{username}-playbooks"))
            .bind(serde_json::json!([Action::Read, Action::Update, Action::Execute, Action::ExecuteNative, Action::Connect, Action::DelegateCredentials]))
            .bind(serde_json::json!([ResourceType::PlaybookJobTemplate, ResourceType::PlaybookSchedule, ResourceType::PlaybookProject, ResourceType::PlaybookTargetSet, ResourceType::PlaybookExecutionEnvironment, ResourceType::ConnectionTarget]))
            .bind(serde_json::json!([format!("user:{user}")])).execute(pool).await?;
        let cookie = common::login_and_get_cookie(&harness.app, &username, common::TEST_ADMIN_PASSWORD).await.ok_or("editor login failed")?;
        let job = job_id("system-auto-update-inventory");
        let job_uri = format!("/api/v1/playbooks/job-templates/{job}");
        let schedule_id = inventory_schedule_id();
        let schedule_uri = format!("/api/v1/playbooks/schedules/{schedule_id}");
        let admin_owner: Uuid = sqlx::query_scalar("SELECT owner_user_id FROM playbook_schedule WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        let owner_username: String = sqlx::query_scalar("SELECT username FROM identity_user WHERE id=$1").bind(admin_owner).fetch_one(pool).await?;
        let owner_cookie = common::login_and_get_cookie(&harness.app, &owner_username, common::TEST_ADMIN_PASSWORD).await.ok_or("schedule owner login failed")?;
        sqlx::query("UPDATE playbook_schedule SET owner_user_id=$2 WHERE id=$1").bind(schedule_id).bind(user).execute(pool).await?;
        let (status, _) = common::request(&harness.app,"PATCH",&job_uri,Some("{\"enabled\":true}"),Some(&cookie)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let enabled: bool = sqlx::query_scalar("SELECT enabled FROM playbook_job_template WHERE id=$1").bind(job).fetch_one(pool).await?;
        assert!(!enabled);
        let (status, _) = common::request(&harness.app,"PATCH",&schedule_uri,Some("{\"enabled\":true}"),Some(&cookie)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let enabled: bool = sqlx::query_scalar("SELECT enabled FROM playbook_schedule WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        assert!(!enabled);
        sqlx::query("UPDATE playbook_schedule SET owner_user_id=$2 WHERE id=$1").bind(schedule_id).bind(admin_owner).execute(pool).await?;
        let (status, body) = common::request(&harness.app,"PATCH",&job_uri,Some("{\"enabled\":true}"),Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let (status, body) = common::request(&harness.app,"PATCH",&job_uri,Some("{\"enabled\":true,\"revision\":{\"kind\":\"current\"}}"),Some(&cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        sqlx::query("UPDATE playbook_execution_environment SET image=$2 WHERE id=$1")
            .bind(ee).bind(format!("registry.example/ansible@sha256:{}", "0".repeat(64))).execute(pool).await?;
        let record = Uuid::now_v7();
        sqlx::query("INSERT INTO connconf_record (id,name,protocol,enabled) VALUES ($1,'inventory-admin-enable','ssh',true)").bind(record).execute(pool).await?;
        sqlx::query("INSERT INTO connconf_assignment (id,record_id,scope_type,scope_id,enabled) VALUES ($1,$2,'global',NULL,true)")
            .bind(Uuid::now_v7()).bind(record).execute(pool).await?;
        insert_inventory_vm(pool,"inventory-enable-host","198.18.58.1/24").await?;
        let target_set = piping_backend::contexts::playbooks::domain::catalog::inventory_target_set_id();
        let (status, response) = common::request(&harness.app, "GET",
            &format!("/api/v1/playbooks/target-sets/{target_set}/preview?check_connections=true"), None, Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        let precheck: serde_json::Value = serde_json::from_slice(&response)?;
        assert!(precheck["total"].as_i64().is_some_and(|count| count > 0));
        assert_eq!(precheck["connection_readiness"]["ready_hosts"], 0);
        assert!(precheck["connection_readiness"]["unprepared_hosts"].as_i64().is_some_and(|count| count > 0));
        let initial: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar("SELECT next_run_at FROM playbook_schedule WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        assert!(initial.is_none());
        let before_enable = chrono::Utc::now();
        let (status, response) = common::request(&harness.app,"PATCH",&schedule_uri,Some("{\"enabled\":true}"),Some(&owner_cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&response));
        let cursor: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT next_run_at FROM playbook_schedule WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        assert!(cursor > before_enable && cursor <= before_enable + chrono::Duration::hours(25));
        assert_eq!(cursor.time(), chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"));
        sqlx::query("UPDATE playbook_schedule SET owner_user_id=$2 WHERE id=$1").bind(schedule_id).bind(user).execute(pool).await?;
        let (status, response) = common::request(&harness.app,"PATCH",&schedule_uri,Some("{\"enabled\":true,\"name\":\"Inventory schedule\"}"),Some(&cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&response));
        let preserved: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT next_run_at FROM playbook_schedule WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        assert_eq!(preserved, cursor);
        Ok(())
    }.await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis for the isolated HTTP harness"]
async fn builtin_inventory_instance_seed_is_dynamic_and_preserves_operator_edits() -> TestResult {
    use piping_backend::contexts::playbooks::domain::catalog::{
        inventory_schedule_id, inventory_target_set_id,
    };
    let ee = Uuid::parse_str("00000000-0000-7000-8000-000000000301")?;
    let (harness, _resolver) = harness_with_image_resolver(|settings| {
        settings.playbook_runtime.catalog_path = Some(shipped_catalog());
        settings.playbook_runtime.default_execution_environment_id = Some(ee);
    })
    .await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let repo = SqlxPlaybookRepository::new(pool.clone());
        let job_id = job_id("system-auto-update-inventory");
        let schedule_id = inventory_schedule_id();
        let target_id = inventory_target_set_id();
        for path in [format!("/api/v1/playbooks/job-templates/{job_id}"), format!("/api/v1/playbooks/schedules/{schedule_id}")] {
            let (status, body) = common::request(&harness.app, "GET", &path, None, Some(&harness.cookie)).await?;
            assert_eq!(status, StatusCode::OK);
            let object: serde_json::Value = serde_json::from_slice(&body)?;
            assert_eq!(object["enabled"], false, "fresh startup object must be disabled: {path}");
        }
        let job = repo.get_job_template(job_id).await?.expect("builtin job");
        assert!(!job.enabled);
        assert!(matches!(job.revision, piping_backend::contexts::playbooks::domain::RevisionSelection::Current));
        let schedule = repo.get_schedule(schedule_id).await?.expect("builtin schedule");
        assert!(!schedule.enabled);
        assert_eq!(schedule.metadata["builtin_catalog_slug"], "system-auto-update-inventory");
        let is_admin: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM identity_user u JOIN rbac_role_assignment a ON a.user_id=u.id JOIN rbac_role r ON r.id=a.role_id WHERE u.id=$1 AND u.status='active' AND r.name='admin')")
            .bind(schedule.owner_user_id).fetch_one(pool).await?;
        assert!(is_admin);

        let record = Uuid::now_v7();
        sqlx::query("INSERT INTO connconf_record (id,name,protocol,enabled) VALUES ($1,'inventory-test-winrm','winrm',true)")
            .bind(record).execute(pool).await?;
        sqlx::query("INSERT INTO connconf_assignment (id,record_id,scope_type,scope_id,enabled) VALUES ($1,$2,'global',NULL,true)")
            .bind(Uuid::now_v7()).bind(record).execute(pool).await?;
        let first = insert_inventory_vm(pool, "inventory-first", "198.18.57.1/24").await?;
        let before = repo.preview_target_set(target_id, 100).await?.expect("target set");
        assert!(before.items.iter().any(|item| item.target_id == first));
        let later = insert_inventory_vm(pool, "inventory-later", "198.18.57.2/24").await?;
        let after = repo.preview_target_set(target_id, 100).await?.expect("target set");
        assert!(after.items.iter().any(|item| item.target_id == later));
        let selector = match &schedule.targets {
            piping_backend::contexts::playbooks::domain::ScheduleTargets::Dynamic { selector, .. } => selector,
            _ => panic!("builtin schedule must use a dynamic selector"),
        };
        let scheduled_targets = repo.resolve_target_selector(selector, 100).await?;
        assert!(scheduled_targets.iter().any(|item| item.target_id == later));

        let fixed = harness.state.services.playbooks.get_project(project_id()).await?.expect("project").current_revision_id.expect("revision");
        sqlx::query("UPDATE playbook_job_template SET enabled=true, revision_selection=$2, options=jsonb_set(options,'{extra_vars}','{\"operator\":true}') WHERE id=$1")
            .bind(job_id).bind(serde_json::json!({"kind":"fixed","revision_id":fixed})).execute(pool).await?;
        sqlx::query("UPDATE playbook_target_set SET selector = selector || '{\"status\":[\"active\"]}'::jsonb WHERE id=$1")
            .bind(target_id).execute(pool).await?;
        let replacement_owner = Uuid::now_v7();
        sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,'inventory-owner','inventory-owner@example.invalid','active','local')")
            .bind(replacement_owner).execute(pool).await?;
        sqlx::query("UPDATE playbook_schedule SET owner_user_id=$2,enabled=true,next_run_at=now()+interval '1 day',cron_expression='15 3 * * *',overrides='{\"extra_vars\":{\"operator\":true}}',targets=targets || '{\"selector\":{\"status\":[\"active\"]}}'::jsonb WHERE id=$1")
            .bind(schedule_id).bind(replacement_owner).execute(pool).await?;
        let before_job: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(t) FROM playbook_job_template t WHERE id=$1").bind(job_id).fetch_one(pool).await?;
        let before_set: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(t) FROM playbook_target_set t WHERE id=$1").bind(target_id).fetch_one(pool).await?;
        let before_schedule: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(s) FROM playbook_schedule s WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        load_catalog_with_owner(Path::new(&shipped_catalog()), Some(ee), &repo, schedule.owner_user_id).await?;
        let after_job: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(t) FROM playbook_job_template t WHERE id=$1").bind(job_id).fetch_one(pool).await?;
        let after_set: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(t) FROM playbook_target_set t WHERE id=$1").bind(target_id).fetch_one(pool).await?;
        let after_schedule: serde_json::Value = sqlx::query_scalar("SELECT to_jsonb(s) FROM playbook_schedule s WHERE id=$1").bind(schedule_id).fetch_one(pool).await?;
        assert_eq!(before_job, after_job);
        assert_eq!(before_set, after_set);
        assert_eq!(before_schedule, after_schedule);
        Ok(())
    }.await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis for the isolated HTTP harness"]
async fn builtin_lookup_reports_startup_seed_and_requires_permission() -> TestResult {
    let catalog = shipped_catalog();
    let (harness, _resolver) = harness_with_image_resolver(|settings| {
        // The packaged tree is at a different absolute path in the test process.
        settings.playbook_runtime.catalog_path = Some(catalog);
        // No execution environment is enabled for builtin jobs in this instance.
        settings.playbook_runtime.default_execution_environment_id = None;
    })
    .await?;
    let outcome = async {
        let (status, body) = common::request(
            &harness.app,
            "GET",
            "/api/v1/playbooks/catalog/system-auto-update-inventory",
            None,
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["slug"], "system-auto-update-inventory");
        assert_eq!(body["available"], false);
        assert_eq!(
            body["unavailable_reason"],
            "execution_environment_not_configured"
        );
        assert!(body["template_id"].is_null());

        // The lookup stays behind the existing authorization gate.
        let (anonymous, _) = common::request(
            &harness.app,
            "GET",
            "/api/v1/playbooks/catalog/system-auto-update-inventory",
            None,
            None,
        )
        .await?;
        assert_eq!(anonymous, StatusCode::UNAUTHORIZED);

        // A slug outside the catalog is not a builtin job.
        let (missing, _) = common::request(
            &harness.app,
            "GET",
            "/api/v1/playbooks/catalog/not-a-catalog-entry",
            None,
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(missing, StatusCode::NOT_FOUND);

        // Startup seeded the project and its immutable revision, and no job
        // template without a configured execution environment.
        let projects: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM playbook_project WHERE source->>'kind' = 'system'",
        )
        .fetch_one(&harness.state.db_pool)
        .await?;
        assert_eq!(projects, 1);
        let revisions: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_project_revision")
            .fetch_one(&harness.state.db_pool)
            .await?;
        assert_eq!(revisions, 1);
        let templates: i64 = sqlx::query_scalar("SELECT count(*) FROM playbook_job_template")
            .fetch_one(&harness.state.db_pool)
            .await?;
        assert_eq!(templates, 0);
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis for the isolated HTTP harness"]
async fn builtin_revision_selection_obeys_project_boundary() -> TestResult {
    let (harness, _resolver) = harness_with_image_resolver(|settings| {
        settings.playbook_runtime.catalog_path = Some(shipped_catalog());
        settings.playbook_runtime.default_execution_environment_id =
            Some(Uuid::parse_str("00000000-0000-7000-8000-000000000301").expect("seeded EE"));
    })
    .await?;
    let outcome = async {
        let service = &harness.state.services.playbooks;
        let builtin = service
            .get_project(project_id())
            .await?
            .expect("system project");
        let fixed = builtin.current_revision_id.expect("system revision");
        let other = service
            .create_project(
                CreateProjectInput {
                    name: "Operator project".into(),
                    description: None,
                    source: ProjectSource::Editable,
                },
                None,
            )
            .await?;
        let foreign = other.current_revision_id.expect("editable revision");
        let uri = format!(
            "/api/v1/playbooks/job-templates/{}",
            job_id("system-auto-update-inventory")
        );
        let patch = |revision: Uuid| {
            serde_json::json!({"revision": {"kind": "fixed", "revision_id": revision}}).to_string()
        };
        let (status, _) = common::request(
            &harness.app,
            "PATCH",
            &uri,
            Some(&patch(fixed)),
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = common::request(
            &harness.app,
            "PATCH",
            &uri,
            Some(&patch(foreign)),
            Some(&harness.cookie),
        )
        .await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let stored = service
            .get_job_template(job_id("system-auto-update-inventory"))
            .await?
            .expect("builtin job");
        assert_eq!(
            stored.revision,
            piping_backend::contexts::playbooks::domain::RevisionSelection::Fixed {
                revision_id: fixed
            }
        );
        Ok(())
    }
    .await;
    isolated_app::shutdown(harness).await?;
    outcome
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis for the isolated HTTP harness"]
async fn builtin_fixed_launch_uses_selected_snapshot_and_rejects_incompatible_snapshots()
-> TestResult {
    let scratch = tempfile::tempdir()?;
    copy_catalog(Path::new(&shipped_catalog()), scratch.path())?;
    let root = scratch.path().to_path_buf();
    let ee = Uuid::parse_str("00000000-0000-7000-8000-000000000301")?;
    let catalog_path = root.to_string_lossy().into_owned();
    let (harness, resolver) = harness_with_image_resolver(|settings| {
        settings.playbook_runtime.catalog_path = Some(catalog_path);
        settings.playbook_runtime.default_execution_environment_id = Some(ee);
    })
    .await?;
    let outcome = async {
        let pool = &harness.state.db_pool;
        let service = &harness.state.services.playbooks;
        let template = job_id("system-auto-update-inventory");
        let uri = format!("/api/v1/playbooks/job-templates/{template}");
        let launch_uri = format!("{uri}/launch");
        let (status, body) = common::request(&harness.app, "GET", &uri, None, Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::OK);
        let job: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(job["enabled"], false);
        let (status, _) = common::request(&harness.app, "POST", &launch_uri, Some("{}"), Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let project = service.get_project(project_id()).await?.expect("system project");
        let revision_a = project.current_revision_id.expect("catalog revision A");
        let tree_a = service.get_project_revision(project.id, revision_a).await?.expect("revision A").tree_sha256;
        // The stock migration uses an unpinned local image; this isolated fixture
        // sets the same digest-shaped image used by the native launch tests.
        sqlx::query("UPDATE playbook_execution_environment SET image = $2 WHERE id = $1")
            .bind(ee).bind(format!("registry.example/ansible@sha256:{}", "0".repeat(64)))
            .execute(pool).await?;
        let update = serde_json::json!({
            "enabled": true,
            "revision": {"kind": "fixed", "revision_id": revision_a},
            "inventory": {"kind": "native", "sources": ["inventory/instance.yml"], "ssh_record_id": null}
        }).to_string();
        let (status, body) = common::request(&harness.app, "PATCH", &uri, Some(&update), Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let schema_a = service.get_job_template_vars_schema(template).await?
            .expect("template schema").revision.expect("schema revision");

        let playbook = root.join("system/auto-update-inventory.yml");
        let mut contents = std::fs::read_to_string(&playbook)?;
        contents.push_str("\n# catalog revision B\n");
        std::fs::write(&playbook, contents)?;
        let schema_path = root.join("system/auto-update-inventory.vars-schema.json");
        let schema = std::fs::read_to_string(&schema_path)?;
        std::fs::write(&schema_path, schema.replace("Update OS platform", "Updated OS platform"))?;
        let repository = SqlxPlaybookRepository::new(pool.clone());
        let second = load_system_catalog(&root, Some(ee), &repository).await?;
        assert!(service.get_job_template(template).await?.expect("job").enabled);
        assert_ne!(revision_a, second.revision_id);
        assert_ne!(tree_a, second.tree_sha256);
        let (status, body) = common::request(&harness.app, "POST", &launch_uri, Some("{}"), Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
        // The accepted launch went through the runner contract: the resolver saw
        // the template's configured execution image, and its answer had to pass
        // `validate_for` for the run group to be persisted at all.
        let configured_image = format!("registry.example/ansible@sha256:{}", "0".repeat(64));
        let resolved = resolver.requests();
        assert!(
            !resolved.is_empty()
                && resolved
                    .iter()
                    .all(|request| request.image == configured_image),
            "the launch must resolve the template's configured execution image: {resolved:?}"
        );
        let created: serde_json::Value = serde_json::from_slice(&body)?;
        let spec = &created["run_group"]["launch_spec"];
        assert_eq!(spec["revision_id"], revision_a.to_string());
        assert_eq!(spec["tree_sha256"], tree_a);
        assert_eq!(spec["vars_schema"]["revision"], schema_a);
        let group_id = Uuid::parse_str(created["run_group"]["id"].as_str().ok_or("missing run group id")?)?;
        let persisted: serde_json::Value = sqlx::query_scalar("SELECT launch_spec FROM playbook_run_group WHERE id = $1")
            .bind(group_id).fetch_one(pool).await?;
        assert_eq!(&persisted, spec);
        let counts = group_and_run_counts(pool, template).await?;
        assert_eq!(counts.0, 1);

        let other = service.create_project(CreateProjectInput {
            name: "Foreign project for revision test".into(), description: None, source: ProjectSource::Editable,
        }, None).await?;
        let foreign = other.current_revision_id.expect("foreign revision");
        let foreign_patch = serde_json::json!({"revision": {"kind": "fixed", "revision_id": foreign}}).to_string();
        let (status, _) = common::request(&harness.app, "PATCH", &uri, Some(&foreign_patch), Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(group_and_run_counts(pool, template).await?, counts);

        let manifest_path = root.join("piping-playbooks.yaml");
        let manifest = std::fs::read_to_string(&manifest_path)?;
        std::fs::copy(&playbook, root.join("system/renamed-inventory.yml"))?;
        std::fs::write(&manifest_path, manifest.replace("entrypoint_file: system/auto-update-inventory.yml", "entrypoint_file: system/renamed-inventory.yml"))?;
        load_system_catalog(&root, Some(ee), &repository).await?;
        let (status, body) = common::request(&harness.app, "POST", &launch_uri, Some("{}"), Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&body));
        assert_eq!(group_and_run_counts(pool, template).await?, counts);

        let schema = root.join("system/auto-update-inventory.vars-schema.json");
        std::fs::copy(&schema, root.join("system/renamed-inventory.vars-schema.json"))?;
        let manifest = std::fs::read_to_string(&manifest_path)?;
        let manifest = manifest.replace("entrypoint_file: system/renamed-inventory.yml", "entrypoint_file: system/auto-update-inventory.yml")
            .replace("vars_schema_file: system/auto-update-inventory.vars-schema.json", "vars_schema_file: system/renamed-inventory.vars-schema.json");
        std::fs::write(&manifest_path, manifest)?;
        load_system_catalog(&root, Some(ee), &repository).await?;
        let (status, body) = common::request(&harness.app, "POST", &launch_uri, Some("{}"), Some(&harness.cookie)).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&body));
        assert_eq!(group_and_run_counts(pool, template).await?, counts);
        Ok(())
    }.await;
    isolated_app::shutdown(harness).await?;
    outcome
}
