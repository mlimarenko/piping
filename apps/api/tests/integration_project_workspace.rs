//! Product persistence checks against a database migrated through the project schema.

mod common;

use piping_backend::contexts::playbooks::domain::{
    InventorySelection, JobTemplate, LaunchOptions, ProjectAuth, ProjectEntry, ProjectEntryContent,
    ProjectSource, RevisionChange, RevisionSelection, VarsSchemaSource,
};
use piping_backend::contexts::playbooks::infrastructure::persistence::{
    CreateExecutionEnvironmentRecord, CreateJobTemplateRecord, CreateProjectRecord,
    PlaybookRepository, SqlxPlaybookRepository,
};
use piping_contracts::playbook_runner::{SnapshotContent, SnapshotEntry, snapshot_tree_sha256};
use piping_inventory_domain::errors::AppError;
use serde_json::json;
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use uuid::Uuid;

type TestError = Box<dyn std::error::Error + Send + Sync>;
type TestResult = Result<(), TestError>;

fn file(path: &str, bytes: &[u8], executable: bool) -> ProjectEntry {
    ProjectEntry {
        path: path.to_string(),
        content: ProjectEntryContent::File {
            bytes: bytes.to_vec(),
            executable,
        },
    }
}

fn create_record(source: ProjectSource) -> CreateProjectRecord {
    CreateProjectRecord {
        name: format!("workspace-proof-{}", Uuid::now_v7()),
        description: None,
        source,
        user_id: None,
    }
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn changing_git_reference_invalidates_current_but_preserves_fixed_revision() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    let repo = SqlxPlaybookRepository::new(pool);
    let source = |reference: &str| ProjectSource::Git {
        url: "https://example.invalid/project.git".to_string(),
        reference: reference.to_string(),
        auth: ProjectAuth::Anonymous,
    };
    let project = repo.create_project(create_record(source("main"))).await?;
    let revision = repo
        .import_project_revision(
            project.id,
            None,
            project.updated_at,
            "a".repeat(40),
            vec![file("site.yml", b"---\n", false)],
            None,
        )
        .await?;
    let unchanged = repo
        .update_project(project.id, create_record(source("main")))
        .await?
        .ok_or("project missing")?;
    assert_eq!(unchanged.current_revision_id, Some(revision.revision_id));
    let changed = repo
        .update_project(project.id, create_record(source("other")))
        .await?
        .ok_or("project missing")?;
    assert_eq!(changed.current_revision_id, None);
    assert!(
        repo.get_project_revision(project.id, revision.revision_id)
            .await?
            .is_some()
    );
    assert!(repo.delete_project(project.id).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn revisions_preserve_binary_modes_and_reject_stale_or_partial_edits() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    let repo = SqlxPlaybookRepository::new(pool.clone());
    let project = repo
        .create_project(create_record(ProjectSource::Editable))
        .await?;
    let base = project
        .current_revision_id
        .ok_or("editable project has no initial revision")?;
    let binary = file("files/blob", &[0, 255, 128, 10], true);
    let config = file(
        "ansible.cfg",
        b"[defaults]\nstdout_callback=default\n",
        false,
    );
    let link = ProjectEntry {
        path: "roles/blob".to_string(),
        content: ProjectEntryContent::Symlink {
            target: "../files/blob".to_string(),
        },
    };
    let first = repo
        .change_project_revision(
            project.id,
            base,
            vec![binary.clone(), config.clone(), link.clone()]
                .into_iter()
                .map(|entry| RevisionChange::Put { entry })
                .collect(),
            None,
        )
        .await?;
    assert!(first.entries.contains(&binary));
    assert!(first.entries.contains(&config));
    assert!(first.entries.contains(&link));
    assert!(
        repo.get_project_revision(project.id, base)
            .await?
            .ok_or("base missing")?
            .entries
            .is_empty()
    );

    let stale = repo
        .change_project_revision(
            project.id,
            base,
            vec![RevisionChange::Delete {
                path: "files".to_string(),
            }],
            None,
        )
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))));
    let rejected = repo
        .change_project_revision(
            project.id,
            first.revision_id,
            vec![
                RevisionChange::Put {
                    entry: file("would-be-partial", b"must not persist", false),
                },
                RevisionChange::Put {
                    entry: file("../escape", b"bad", false),
                },
            ],
            None,
        )
        .await;
    assert!(matches!(rejected, Err(AppError::Validation(_))));
    assert_eq!(
        repo.get_project(project.id)
            .await?
            .ok_or("project missing")?
            .current_revision_id,
        Some(first.revision_id)
    );
    let reread = repo
        .get_project_revision(project.id, first.revision_id)
        .await?
        .ok_or("revision missing")?;
    assert_eq!(reread.tree_sha256, first.tree_sha256);
    assert_eq!(reread.entries, first.entries);
    let direct_mutation =
        sqlx::query("UPDATE playbook_project_revision SET entries='[]' WHERE revision_id=$1")
            .bind(first.revision_id)
            .execute(&pool)
            .await;
    assert!(direct_mutation.is_err());
    assert!(repo.delete_project(project.id).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn concurrent_revision_writers_have_one_winner() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    let repo = SqlxPlaybookRepository::new(pool);
    let project = repo
        .create_project(create_record(ProjectSource::Editable))
        .await?;
    let base = project
        .current_revision_id
        .ok_or("initial revision missing")?;
    let (left, right) = tokio::join!(
        repo.change_project_revision(
            project.id,
            base,
            vec![RevisionChange::Put {
                entry: file("left", b"left", false)
            }],
            None
        ),
        repo.change_project_revision(
            project.id,
            base,
            vec![RevisionChange::Put {
                entry: file("right", b"right", false)
            }],
            None
        ),
    );
    let winner = match (left, right) {
        (Ok(revision), Err(AppError::Conflict(_))) | (Err(AppError::Conflict(_)), Ok(revision)) => {
            revision
        }
        outcomes => {
            return Err(
                format!("expected one successful edit and one conflict: {outcomes:?}").into(),
            );
        }
    };
    assert_eq!(winner.entries.len(), 1);
    assert_eq!(
        repo.get_project(project.id)
            .await?
            .ok_or("project missing")?
            .current_revision_id,
        Some(winner.revision_id)
    );
    assert!(repo.delete_project(project.id).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn acquired_git_tree_is_read_only_and_fork_is_independently_editable() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    let repo = SqlxPlaybookRepository::new(pool);
    let project = repo
        .create_project(create_record(ProjectSource::Git {
            url: "https://example.invalid/project.git".to_string(),
            reference: "main".to_string(),
            auth: ProjectAuth::Anonymous,
        }))
        .await?;
    assert!(project.current_revision_id.is_none());
    // Controlled acquisition result: this test performs no Git operation.
    let imported = repo
        .import_project_revision(
            project.id,
            None,
            project.updated_at,
            "a".repeat(40),
            vec![file("site.yml", b"---\n- hosts: all\n  tasks: []\n", false)],
            None,
        )
        .await?;
    let edit = repo
        .change_project_revision(
            project.id,
            imported.revision_id,
            vec![RevisionChange::Put {
                entry: file("forbidden", b"write", false),
            }],
            None,
        )
        .await;
    assert!(matches!(edit, Err(AppError::Conflict(_))));
    let fork = repo
        .fork_project(
            project.id,
            imported.revision_id,
            format!("fork-{}", Uuid::now_v7()),
            None,
        )
        .await?;
    assert!(matches!(fork.source, ProjectSource::Editable));
    let fork_base = fork.current_revision_id.ok_or("fork revision missing")?;
    let fork_revision = repo
        .get_project_revision(fork.id, fork_base)
        .await?
        .ok_or("fork snapshot missing")?;
    assert_eq!(fork_revision.tree_sha256, imported.tree_sha256);
    let changed = repo
        .change_project_revision(
            fork.id,
            fork_base,
            vec![RevisionChange::Put {
                entry: file("new", &[0, 255], true),
            }],
            None,
        )
        .await?;
    assert_ne!(changed.tree_sha256, imported.tree_sha256);
    assert_eq!(
        repo.get_project_revision(project.id, imported.revision_id)
            .await?
            .ok_or("source revision missing")?
            .entries,
        imported.entries
    );
    assert!(repo.delete_project(fork.id).await?);
    assert!(repo.delete_project(project.id).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn git_import_rejects_source_change_even_without_an_existing_revision() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    let repo = SqlxPlaybookRepository::new(pool.clone());
    let project = repo
        .create_project(create_record(ProjectSource::Git {
            url: "https://example.invalid/first.git".into(),
            reference: "main".into(),
            auth: ProjectAuth::Anonymous,
        }))
        .await?;
    // Advance deterministically while both old/new sources have no revision.
    sqlx::query("UPDATE playbook_project SET source=jsonb_set(source,'{url}','\"https://example.invalid/second.git\"'), updated_at=updated_at+interval '1 second' WHERE id=$1")
        .bind(project.id).execute(&pool).await?;
    let stale = repo
        .import_project_revision(
            project.id,
            None,
            project.updated_at,
            "a".repeat(40),
            vec![file("site.yml", b"---\n", false)],
            None,
        )
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))));
    assert!(
        repo.get_project(project.id)
            .await?
            .ok_or("project missing")?
            .current_revision_id
            .is_none()
    );
    assert!(repo.delete_project(project.id).await?);
    Ok(())
}

const INTEGER_PORT_SCHEMA: &str = r#"{"type":"object","properties":{"server_port":{"type":"integer"}},"required":["server_port"]}"#;
const STRING_PORT_SCHEMA: &str = r#"{"type":"object","properties":{"server_port":{"type":"string"}},"required":["server_port"]}"#;

fn git_source() -> ProjectSource {
    ProjectSource::Git {
        url: "https://example.invalid/git-version.git".into(),
        reference: "main".into(),
        auth: ProjectAuth::Anonymous,
    }
}

/// Controlled acquisition result: these tests perform no Git operation.
fn snapshot_digest(entries: &[ProjectEntry]) -> String {
    let entries: Vec<SnapshotEntry> = entries
        .iter()
        .map(|entry| SnapshotEntry {
            path: entry.path.clone(),
            content: match &entry.content {
                ProjectEntryContent::File { bytes, executable } => SnapshotContent::File {
                    bytes: bytes.clone(),
                    executable: *executable,
                },
                ProjectEntryContent::Symlink { target } => SnapshotContent::Symlink {
                    target: target.clone(),
                },
            },
        })
        .collect();
    snapshot_tree_sha256(&entries).expect("snapshot digest")
}

async fn git_project_with_environment(
    repo: &SqlxPlaybookRepository,
) -> Result<(piping_backend::contexts::playbooks::domain::Project, Uuid), TestError> {
    let project = repo.create_project(create_record(git_source())).await?;
    let environment = repo
        .create_execution_environment(CreateExecutionEnvironmentRecord {
            name: format!("git-version-environment-{}", Uuid::now_v7()),
            description: None,
            image: format!("example.test/ansible@sha256:{}", "a".repeat(64)),
            pull_policy: "never".into(),
            runner_group: "default".into(),
            enabled: true,
            env: json!({}),
            settings: json!({}),
            metadata: json!({}),
            user_id: None,
        })
        .await?;
    Ok((project, environment.id))
}

fn git_template(
    project_id: Uuid,
    environment_id: Uuid,
    revision: RevisionSelection,
    values: serde_json::Value,
) -> JobTemplate {
    JobTemplate {
        enabled: true,
        id: Uuid::now_v7(),
        name: format!("git-version-job-{}", Uuid::now_v7()),
        project_id,
        workdir: ".".into(),
        playbook_paths: vec!["site.yml".into()],
        revision,
        inventory: InventorySelection::Native {
            sources: vec!["inventory.yml".into()],
            ssh_record_id: None,
        },
        vars_schema: VarsSchemaSource::ProjectFile {
            path: "vars/site.json".into(),
        },
        options: LaunchOptions {
            argv: Vec::new(),
            extra_vars: values,
            limit: None,
            env: Default::default(),
            secret_refs: Default::default(),
            timeout_seconds: 300,
        },
        execution_environment_id: environment_id,
    }
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn git_promotion_rejects_an_incompatible_current_job_and_keeps_the_stored_revision()
-> TestResult {
    let pool = common::build_test_db_pool().await?;
    piping_backend::storage::database::migrations::run_migrations(&pool).await?;
    let repo = SqlxPlaybookRepository::new(pool.clone());
    let (project, environment_id) = git_project_with_environment(&repo).await?;
    let first_entries = vec![
        file("inventory.yml", b"all:\n  hosts: {}\n", false),
        file("site.yml", b"---\n- hosts: all\n  tasks: []\n", false),
        file("vars/site.json", INTEGER_PORT_SCHEMA.as_bytes(), false),
    ];
    let first = repo
        .import_project_revision(
            project.id,
            None,
            project.updated_at,
            "a".repeat(40),
            first_entries.clone(),
            None,
        )
        .await?;
    let current = repo
        .create_job_template(CreateJobTemplateRecord {
            template: git_template(
                project.id,
                environment_id,
                RevisionSelection::Current,
                json!({"server_port": 8080}),
            ),
            user_id: None,
        })
        .await?;
    let pinned = repo
        .create_job_template(CreateJobTemplateRecord {
            template: git_template(
                project.id,
                environment_id,
                RevisionSelection::Fixed {
                    revision_id: first.revision_id,
                },
                json!({"server_port": 8080}),
            ),
            user_id: None,
        })
        .await?;

    let retyped = vec![
        file("inventory.yml", b"all:\n  hosts: {}\n", false),
        file("site.yml", b"---\n- hosts: all\n  tasks: []\n", false),
        file("vars/site.json", STRING_PORT_SCHEMA.as_bytes(), false),
    ];
    let project = repo
        .get_project(project.id)
        .await?
        .ok_or("project missing")?;
    let rejected = repo
        .import_project_revision(
            project.id,
            project.current_revision_id,
            project.updated_at,
            "b".repeat(40),
            retyped.clone(),
            None,
        )
        .await;
    let error = match rejected {
        Err(AppError::Validation(message)) => message,
        other => return Err(format!("expected a parameter refusal, got {other:?}").into()),
    };
    assert!(
        error.contains(&current.name),
        "the refusal must name the current job it breaks: {error}"
    );
    let unchanged = repo
        .get_project(project.id)
        .await?
        .ok_or("project missing")?;
    assert_eq!(unchanged.current_revision_id, Some(first.revision_id));
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM playbook_project_revision WHERE project_id = $1")
            .bind(project.id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored, 1,
        "an incompatible candidate revision is not stored"
    );
    let unchanged_job = repo
        .get_job_template(current.id)
        .await?
        .ok_or("job missing")?;
    assert_eq!(unchanged_job.revision, RevisionSelection::Current);
    assert_eq!(
        unchanged_job.options.extra_vars,
        json!({"server_port": 8080})
    );

    let compatible = vec![
        file("inventory.yml", b"all:\n  hosts: {}\n", false),
        file(
            "site.yml",
            b"---\n- hosts: all\n  tasks:\n    - debug: {}\n",
            false,
        ),
        file("vars/site.json", INTEGER_PORT_SCHEMA.as_bytes(), false),
    ];
    let promoted = repo
        .import_project_revision(
            project.id,
            Some(first.revision_id),
            unchanged.updated_at,
            "c".repeat(40),
            compatible.clone(),
            None,
        )
        .await?;
    let reread = repo
        .get_project_revision(project.id, promoted.revision_id)
        .await?
        .ok_or("promoted revision missing")?;
    assert_eq!(reread.source_commit_oid, Some("c".repeat(40)));
    assert_eq!(reread.tree_sha256, snapshot_digest(&compatible));
    assert_eq!(&reread.entries, &promoted.entries);
    assert_eq!(
        repo.get_project(project.id)
            .await?
            .ok_or("project missing")?
            .current_revision_id,
        Some(promoted.revision_id)
    );
    assert_eq!(
        repo.get_job_template(pinned.id)
            .await?
            .ok_or("pinned job missing")?
            .revision,
        RevisionSelection::Fixed {
            revision_id: first.revision_id
        },
        "a fixed pin keeps its revision across a promotion"
    );
    assert_eq!(
        repo.get_project_revision(project.id, first.revision_id)
            .await?
            .ok_or("pinned revision missing")?
            .entries,
        first.entries
    );

    assert!(repo.delete_job_template(current.id).await?);
    assert!(repo.delete_job_template(pinned.id).await?);
    assert!(repo.delete_project(project.id).await?);
    assert!(repo.delete_execution_environment(environment_id).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn concurrent_git_imports_leave_one_revision_with_its_own_commit_and_tree() -> TestResult {
    let pool = common::build_test_db_pool().await?;
    piping_backend::storage::database::migrations::run_migrations(&pool).await?;
    let repo = SqlxPlaybookRepository::new(pool);
    let (project, environment_id) = git_project_with_environment(&repo).await?;
    let first = repo
        .import_project_revision(
            project.id,
            None,
            project.updated_at,
            "a".repeat(40),
            vec![file("site.yml", b"---\n", false)],
            None,
        )
        .await?;
    let project = repo
        .get_project(project.id)
        .await?
        .ok_or("project missing")?;
    let left = vec![file("site.yml", b"left\n", false)];
    let right = vec![file("site.yml", b"right\n", false)];
    let (left_result, right_result) = tokio::join!(
        repo.import_project_revision(
            project.id,
            Some(first.revision_id),
            project.updated_at,
            "b".repeat(40),
            left.clone(),
            None,
        ),
        repo.import_project_revision(
            project.id,
            Some(first.revision_id),
            project.updated_at,
            "d".repeat(40),
            right.clone(),
            None,
        ),
    );
    let winner = match (left_result, right_result) {
        (Ok(winner), Err(AppError::Conflict(_))) | (Err(AppError::Conflict(_)), Ok(winner)) => {
            winner
        }
        outcomes => {
            return Err(format!("expected one import and one conflict: {outcomes:?}").into());
        }
    };
    let candidate = if winner.source_commit_oid == Some("b".repeat(40)) {
        &left
    } else {
        assert_eq!(winner.source_commit_oid, Some("d".repeat(40)));
        &right
    };
    let stored = repo
        .get_project_revision(project.id, winner.revision_id)
        .await?
        .ok_or("winning revision missing")?;
    assert_eq!(stored.source_commit_oid, winner.source_commit_oid);
    assert_eq!(stored.tree_sha256, snapshot_digest(candidate));
    assert_eq!(stored.entries, winner.entries);
    assert_eq!(stored.entries, *candidate);
    assert_eq!(
        repo.get_project(project.id)
            .await?
            .ok_or("project missing")?
            .current_revision_id,
        Some(winner.revision_id),
        "the project points at the revision whose snapshot was returned"
    );
    assert!(repo.delete_project(project.id).await?);
    assert!(repo.delete_execution_environment(environment_id).await?);
    Ok(())
}

/// The template write and the promotion serialize on the project row: the
/// writer's `FOR SHARE` request stays ungranted while a transaction holds the
/// row, so validation can never run against a revision that is not yet the one
/// the write commits with. Observed from `pg_locks`, not from timing.
#[tokio::test]
#[ignore = "requires an isolated migrated PostgreSQL fixture"]
async fn template_write_waits_for_the_project_lock_a_promotion_holds() -> TestResult {
    let url = common::database_url();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_secs(30))
        .connect(&url)
        .await?;
    piping_backend::storage::database::migrations::run_migrations(&pool).await?;
    let repo = SqlxPlaybookRepository::new(pool.clone());
    let (project, environment_id) = git_project_with_environment(&repo).await?;
    repo.import_project_revision(
        project.id,
        None,
        project.updated_at,
        "a".repeat(40),
        vec![
            file("site.yml", b"---\n", false),
            file("vars/site.json", INTEGER_PORT_SCHEMA.as_bytes(), false),
        ],
        None,
    )
    .await?;
    let template = git_template(
        project.id,
        environment_id,
        RevisionSelection::Current,
        json!({"server_port": 8080}),
    );

    let mut holder = pool.acquire().await?;
    sqlx::query("BEGIN").execute(&mut *holder).await?;
    sqlx::query("SELECT id FROM playbook_project WHERE id = $1 FOR UPDATE")
        .bind(project.id)
        .fetch_one(&mut *holder)
        .await?;

    let writer_pool = pool.clone();
    let writer = tokio::spawn(async move {
        SqlxPlaybookRepository::new(writer_pool)
            .create_job_template(CreateJobTemplateRecord {
                template,
                user_id: None,
            })
            .await
    });

    let mut blocked = false;
    for _ in 0..600 {
        // A `FOR SHARE` that waits on a row locked `FOR UPDATE` shows up as an
        // ungranted `transactionid` lock, and that lock type carries no
        // database oid. The fixture is private to this session, so the writer
        // is the only backend that can hold an ungranted request.
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND pid <> pg_backend_pid()",
        )
        .fetch_one(&pool)
        .await?;
        if waiting > 0 {
            blocked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        blocked,
        "the template write must wait on the project row lock held by the promotion"
    );
    assert!(!writer.is_finished(), "the writer is still blocked");

    sqlx::query("ROLLBACK").execute(&mut *holder).await?;
    let created = writer.await??;
    assert_eq!(created.revision, RevisionSelection::Current);
    assert_eq!(created.options.extra_vars, json!({"server_port": 8080}));
    assert!(repo.delete_job_template(created.id).await?);
    assert!(repo.delete_project(project.id).await?);
    assert!(repo.delete_execution_environment(environment_id).await?);
    Ok(())
}
