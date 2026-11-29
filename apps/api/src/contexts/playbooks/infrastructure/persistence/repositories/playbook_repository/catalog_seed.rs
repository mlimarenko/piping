//! Atomic, idempotent write of the builtin catalog.
//!
//! One transaction owns the single system project, one immutable revision per
//! catalog tree hash and the job definitions of the system entries. A repeated
//! seed with unchanged inputs writes nothing; a changed catalog appends a new
//! revision and never mutates a previous one. Instance settings on an existing
//! job template row (inventory selection, assignments, secret bindings, audit
//! authors) are never reset here.

use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::contexts::playbooks::domain::{
    InventorySelection, JobTemplate, LaunchOptions, ProjectSource, RevisionSelection,
    VarsSchemaSource,
};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};

use super::SeedSystemCatalogRecord;

pub(super) async fn seed_system_catalog(
    pool: &PgPool,
    record: SeedSystemCatalogRecord,
) -> Result<super::SeededSystemCatalog, AppError> {
    let mut tx = pool.begin().await.map_err(classify_sqlx_error_owned)?;
    // Serialize concurrent first starts instead of racing read-then-insert: the
    // loser waits, then observes the winner's committed rows and adopts them.
    // This is database serialization, not a retry loop masking conflicts.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(advisory_lock_key(record.project_id))
        .execute(&mut *tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let mut outcome = super::SeededSystemCatalog::default();

    ensure_project_tx(&mut tx, &record, &mut outcome).await?;
    ensure_revision_tx(&mut tx, &record, &mut outcome).await?;
    let inventory_seed = ensure_inventory_target_set_tx(&mut tx, &record).await?;
    ensure_templates_tx(&mut tx, &record, &mut outcome, inventory_seed).await?;
    if inventory_seed {
        ensure_inventory_schedule_tx(&mut tx, &record).await?;
    }

    tx.commit().await.map_err(classify_sqlx_error_owned)?;
    Ok(outcome)
}

/// Stable 64-bit advisory-lock key of the catalog project identity.
fn advisory_lock_key(project_id: Uuid) -> i64 {
    let bytes = project_id.as_bytes();
    let mut head = [0_u8; 8];
    head.copy_from_slice(&bytes[..8]);
    i64::from_be_bytes(head)
}

async fn ensure_inventory_target_set_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: &SeedSystemCatalogRecord,
) -> Result<bool, AppError> {
    use crate::contexts::playbooks::domain::catalog::{
        INVENTORY_SLUG, inventory_schedule_id, inventory_target_set_id, job_id,
    };
    let Some(owner) = record.inventory_owner_user_id else {
        return Ok(false);
    };
    let Some(template) = record
        .templates
        .iter()
        .find(|entry| entry.id == job_id(INVENTORY_SLUG))
    else {
        return Ok(false);
    };
    let owner_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM identity_user WHERE id = $1 AND status = 'active')",
    )
    .bind(owner)
    .fetch_one(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    if !owner_active {
        return Ok(false);
    }
    let environment_ready: bool = if let Some(id) = template.execution_environment_id {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM playbook_execution_environment WHERE id = $1 AND enabled)",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?
    } else {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM playbook_job_template t JOIN playbook_execution_environment e ON e.id = t.execution_environment_id WHERE t.id = $1 AND e.enabled)")
            .bind(template.id).fetch_one(&mut **tx).await.map_err(classify_sqlx_error_owned)?
    };
    if !environment_ready {
        return Ok(false);
    }
    let target_id = inventory_target_set_id();
    let schedule_id = inventory_schedule_id();
    let marker = sqlx::query(
        "SELECT target_set_id, schedule_id FROM playbook_catalog_instance_seed WHERE slug = $1",
    )
    .bind(INVENTORY_SLUG)
    .fetch_optional(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    if let Some(marker) = marker {
        let existing_target: Uuid = marker
            .try_get("target_set_id")
            .map_err(classify_sqlx_error_owned)?;
        let existing_schedule: Uuid = marker
            .try_get("schedule_id")
            .map_err(classify_sqlx_error_owned)?;
        if existing_target != target_id || existing_schedule != schedule_id {
            return Err(AppError::Conflict(
                "builtin inventory seed identity mismatch".into(),
            ));
        }
    } else {
        let occupied: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM playbook_target_set WHERE id = $1) OR EXISTS(SELECT 1 FROM playbook_schedule WHERE id = $2)")
            .bind(target_id).bind(schedule_id).fetch_one(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
        if occupied {
            return Err(AppError::Conflict(
                "builtin inventory instance identity collision".into(),
            ));
        }
        sqlx::query("INSERT INTO playbook_catalog_instance_seed (slug, target_set_id, schedule_id) VALUES ($1,$2,$3)")
            .bind(INVENTORY_SLUG).bind(target_id).bind(schedule_id).execute(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
    }
    sqlx::query("INSERT INTO playbook_target_set (id,name,mode,selector,created_by_user_id,updated_by_user_id) VALUES ($1,$2,'dynamic',$3,$4,$4) ON CONFLICT (id) DO NOTHING")
        .bind(target_id).bind("Auto-update inventory")
        .bind(serde_json::json!({"runtime": ["ansible"], "connection_protocol": ["ssh", "winrm", "psrp"], "address_bound": true}))
        .bind(owner).execute(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
    Ok(true)
}

async fn ensure_inventory_schedule_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: &SeedSystemCatalogRecord,
) -> Result<(), AppError> {
    use crate::contexts::playbooks::domain::catalog::{
        INVENTORY_SLUG, inventory_schedule_id, inventory_target_set_id, job_id,
    };
    let owner = record.inventory_owner_user_id.ok_or_else(|| {
        AppError::Validation("builtin inventory schedule requires an owner".into())
    })?;
    let selector: serde_json::Value =
        sqlx::query_scalar("SELECT selector FROM playbook_target_set WHERE id = $1")
            .bind(inventory_target_set_id())
            .fetch_one(&mut **tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
    let targets = crate::contexts::playbooks::domain::ScheduleTargets::Dynamic {
        selector,
        target_set_id: Some(inventory_target_set_id()),
    };
    sqlx::query("INSERT INTO playbook_schedule (id,template_id,targets,overrides,owner_user_id,name,cron_expression,timezone,misfire_policy,concurrency_policy,enabled,next_run_at,created_by_user_id,updated_by_user_id,metadata) VALUES ($1,$2,$3,$4,$5,$6,'0 0 * * *','UTC','fire_once','skip_if_running',false,NULL,$5,$5,$7) ON CONFLICT (id) DO NOTHING")
        .bind(inventory_schedule_id()).bind(job_id(INVENTORY_SLUG)).bind(serde_json::to_value(targets)?)
        .bind(serde_json::to_value(crate::contexts::playbooks::domain::ParameterOverrides::default())?)
        .bind(owner).bind("Auto-update inventory").bind(serde_json::json!({"builtin_catalog_slug": INVENTORY_SLUG}))
        .execute(&mut **tx).await.map_err(classify_sqlx_error_owned)?;
    Ok(())
}

/// The catalog project is identified by its deterministic id and nothing else.
/// An existing row with another source, or another project already using that
/// display name, fails closed: the loader never adopts a user project by name.
async fn ensure_project_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: &SeedSystemCatalogRecord,
    outcome: &mut super::SeededSystemCatalog,
) -> Result<(), AppError> {
    let existing = sqlx::query("SELECT name, source FROM playbook_project WHERE id = $1")
        .bind(record.project_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
    if let Some(row) = existing {
        let name: String = row.try_get("name").map_err(classify_sqlx_error_owned)?;
        let source: ProjectSource =
            serde_json::from_value(row.try_get("source").map_err(classify_sqlx_error_owned)?)?;
        let matches = matches!(
            &source,
            ProjectSource::System { key } if key == &record.source_key
        ) && name == record.project_name;
        if !matches {
            return Err(AppError::Conflict(
                "builtin catalog identity collides with an existing playbook project".to_string(),
            ));
        }
        return Ok(());
    }
    let collision: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM playbook_project WHERE name = $1")
            .bind(&record.project_name)
            .fetch_optional(&mut **tx)
            .await
            .map_err(classify_sqlx_error_owned)?;
    if collision.is_some() {
        return Err(AppError::Conflict(
            "builtin catalog name is already used by another playbook project".to_string(),
        ));
    }
    sqlx::query(
        "INSERT INTO playbook_project (id, name, description, source) VALUES ($1,$2,$3,$4)",
    )
    .bind(record.project_id)
    .bind(&record.project_name)
    .bind(&record.project_description)
    .bind(serde_json::to_value(ProjectSource::System {
        key: record.source_key.clone(),
    })?)
    .execute(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    outcome.project_created = true;
    Ok(())
}

/// One immutable revision per catalog tree hash. The revision id is derived from
/// that hash, so a re-seed finds it instead of appending a duplicate, and a
/// changed catalog necessarily receives a new id.
async fn ensure_revision_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: &SeedSystemCatalogRecord,
    outcome: &mut super::SeededSystemCatalog,
) -> Result<(), AppError> {
    let by_tree: Option<Uuid> = sqlx::query_scalar(
        "SELECT revision_id FROM playbook_project_revision WHERE project_id = $1 AND tree_sha256 = $2",
    )
    .bind(record.project_id)
    .bind(&record.tree_sha256)
    .fetch_optional(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    let by_revision: Option<String> = sqlx::query_scalar(
        "SELECT tree_sha256 FROM playbook_project_revision WHERE project_id = $1 AND revision_id = $2",
    )
    .bind(record.project_id)
    .bind(record.revision_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    if by_tree.is_some_and(|revision_id| revision_id != record.revision_id)
        || by_revision
            .as_deref()
            .is_some_and(|tree_sha256| tree_sha256 != record.tree_sha256)
    {
        return Err(AppError::Conflict(
            "builtin catalog revision identity does not match its tree hash".to_string(),
        ));
    }
    if by_tree.is_none() {
        sqlx::query(
            "INSERT INTO playbook_project_revision (revision_id, project_id, tree_sha256, entries) VALUES ($1,$2,$3,$4)",
        )
        .bind(record.revision_id)
        .bind(record.project_id)
        .bind(&record.tree_sha256)
        .bind(serde_json::to_value(&record.entries)?)
        .execute(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?;
        outcome.revision_created = true;
    }
    sqlx::query(
        "UPDATE playbook_project SET current_revision_id = $2, updated_at = now() WHERE id = $1 AND current_revision_id IS DISTINCT FROM $2",
    )
    .bind(record.project_id)
    .bind(record.revision_id)
    .execute(&mut **tx)
    .await
    .map_err(classify_sqlx_error_owned)?;
    Ok(())
}

struct ExistingTemplate {
    enabled: bool,
    project_id: Uuid,
    name: String,
    workdir: String,
    playbook_paths: Vec<String>,
    revision_selection: RevisionSelection,
    inventory: InventorySelection,
    vars_schema: VarsSchemaSource,
    options: LaunchOptions,
    execution_environment_id: Uuid,
}

/// Definition fields are replaced from the manifest; instance settings stay as
/// the owner configured them. A template of another project can never be
/// adopted, even with a matching id.
async fn ensure_templates_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: &SeedSystemCatalogRecord,
    outcome: &mut super::SeededSystemCatalog,
    inventory_seed: bool,
) -> Result<(), AppError> {
    for template in &record.templates {
        let existing = sqlx::query(
            "SELECT enabled, project_id, name, workdir, playbook_paths, revision_selection, inventory, vars_schema, options, execution_environment_id FROM playbook_job_template WHERE id = $1",
        )
        .bind(template.id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(classify_sqlx_error_owned)?
        .map(existing_template_from_row)
        .transpose()?;
        match existing {
            None => {
                let is_inventory = template.id
                    == crate::contexts::playbooks::domain::catalog::job_id(
                        crate::contexts::playbooks::domain::catalog::INVENTORY_SLUG,
                    );
                if is_inventory && !inventory_seed {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO playbook_job_template (id,name,project_id,workdir,playbook_paths,revision_selection,inventory,vars_schema,options,execution_environment_id,enabled,created_by_user_id,updated_by_user_id) VALUES ($1,$2,$3,'.',$4,$5,$6,$7,$8,$9,$10,$11,$11)",
                )
                .bind(template.id)
                .bind(&template.definition.name)
                .bind(record.project_id)
                .bind(&template.definition.playbook_paths)
                .bind(serde_json::to_value(RevisionSelection::Current)?)
                // Only the inventory instance gets the seeded dynamic set;
                // other new catalog jobs start without instance targets.
                .bind(serde_json::to_value(if inventory_seed && template.id == crate::contexts::playbooks::domain::catalog::job_id(crate::contexts::playbooks::domain::catalog::INVENTORY_SLUG) {
                    InventorySelection::Managed { target_set_id: crate::contexts::playbooks::domain::catalog::inventory_target_set_id() }
                } else {
                    InventorySelection::Native { sources: Vec::new(), ssh_record_id: None }
                })?)
                .bind(serde_json::to_value(&template.definition.vars_schema)?)
                .bind(serde_json::to_value(&template.definition.options)?)
                // The configured default is only the seed value of a new row.
                .bind(template.execution_environment_id.ok_or_else(|| {
                    AppError::Validation(
                        "builtin job needs a configured execution environment".to_string(),
                    )
                })?)
                .bind(template.id != crate::contexts::playbooks::domain::job_id("system-auto-update-inventory"))
                .bind(if is_inventory { record.inventory_owner_user_id } else { None })
                .execute(&mut **tx)
                .await
                .map_err(classify_sqlx_error_owned)?;
                outcome.templates_created += 1;
            }
            Some(existing) => {
                if existing.project_id != record.project_id {
                    return Err(AppError::Conflict(
                        "builtin job template identity is owned by another project".to_string(),
                    ));
                }
                let persisted = JobTemplate {
                    id: template.id,
                    enabled: existing.enabled,
                    name: existing.name,
                    project_id: existing.project_id,
                    workdir: existing.workdir,
                    playbook_paths: existing.playbook_paths,
                    revision: existing.revision_selection,
                    inventory: existing.inventory,
                    vars_schema: existing.vars_schema,
                    options: existing.options,
                    execution_environment_id: existing.execution_environment_id,
                };
                if template
                    .definition
                    .matches_template(&persisted, record.project_id)
                {
                    continue;
                }
                // Instance-owned option fields (parameter overrides, runtime env,
                // credentials, timeout) and the execution environment are not in
                // the UPDATE: only the catalog definition moves.
                let mut options = persisted.options.clone();
                options.argv = template.definition.options.argv.clone();
                sqlx::query(
                    "UPDATE playbook_job_template SET name = $2, playbook_paths = $3, vars_schema = $4, options = $5, updated_at = now() WHERE id = $1",
                )
                .bind(template.id)
                .bind(&template.definition.name)
                .bind(&template.definition.playbook_paths)
                .bind(serde_json::to_value(&template.definition.vars_schema)?)
                .bind(serde_json::to_value(&options)?)
                .execute(&mut **tx)
                .await
                .map_err(classify_sqlx_error_owned)?;
                outcome.templates_updated += 1;
            }
        }
    }
    Ok(())
}

fn existing_template_from_row(row: sqlx::postgres::PgRow) -> Result<ExistingTemplate, AppError> {
    Ok(ExistingTemplate {
        enabled: row.try_get("enabled").map_err(classify_sqlx_error_owned)?,
        project_id: row
            .try_get("project_id")
            .map_err(classify_sqlx_error_owned)?,
        name: row.try_get("name").map_err(classify_sqlx_error_owned)?,
        workdir: row.try_get("workdir").map_err(classify_sqlx_error_owned)?,
        playbook_paths: row
            .try_get("playbook_paths")
            .map_err(classify_sqlx_error_owned)?,
        revision_selection: serde_json::from_value(
            row.try_get("revision_selection")
                .map_err(classify_sqlx_error_owned)?,
        )?,
        inventory: serde_json::from_value(
            row.try_get("inventory")
                .map_err(classify_sqlx_error_owned)?,
        )?,
        vars_schema: serde_json::from_value(
            row.try_get("vars_schema")
                .map_err(classify_sqlx_error_owned)?,
        )?,
        options: serde_json::from_value(
            row.try_get("options").map_err(classify_sqlx_error_owned)?,
        )?,
        execution_environment_id: row
            .try_get("execution_environment_id")
            .map_err(classify_sqlx_error_owned)?,
    })
}
