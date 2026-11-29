//! A full restore replaces the RBAC policies, roles and identities of the
//! instance, so reaching the restore engine must require policy and role
//! administration on top of backup UPDATE. Table names and selection rules come
//! from the request payload and cannot grant that authority.

mod common;

use axum::http::StatusCode;
use piping_inventory_domain::inventory::application::{FullBackupArchive, FullBackupSelection};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const EXPORT_PATH: &str = "/api/v1/admin/backup/export";
const IMPORT_PATH: &str = "/api/v1/admin/backup/import";

fn access_table_selection() -> FullBackupSelection {
    FullBackupSelection {
        sections: Vec::new(),
        tables: ["identity_user", "rbac_policy", "rbac_role_assignment"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    }
}

fn import_body(archive: &FullBackupArchive, dry_run: bool) -> String {
    json!({
        "payload": archive,
        "confirmFullRestore": !dry_run,
        "dryRun": dry_run,
        "selection": { "tables": ["identity_user", "rbac_policy", "rbac_role_assignment"] }
    })
    .to_string()
}

async fn access_row_counts(
    db: &sqlx::PgPool,
) -> Result<(i64, i64, i64), Box<dyn std::error::Error + Send + Sync>> {
    let identities: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM identity_user")
        .fetch_one(db)
        .await?;
    let policies: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rbac_policy")
        .fetch_one(db)
        .await?;
    let assignments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rbac_role_assignment")
        .fetch_one(db)
        .await?;
    Ok((identities, policies, assignments))
}

#[tokio::test]
#[ignore = "requires PostgreSQL and Redis"]
async fn restore_requires_policy_and_role_authority_on_top_of_backup_update() -> TestResult {
    let state = common::build_test_app_state().await?;
    let archive = state
        .services
        .backup
        .export_full_backup(false, Some(access_table_selection()))
        .await?;
    let db = state.db_pool.clone();
    let app = piping_backend::app::build_router(state);
    let admin = common::login_and_get_cookie(
        &app,
        common::TEST_ADMIN_USERNAME,
        common::TEST_ADMIN_PASSWORD,
    )
    .await
    .ok_or("admin login failed")?;

    // Synthetic backup operator: READ+UPDATE over BACKUP only. Its role has no
    // policy or role administration grant.
    let suffix = common::unique_suffix();
    let role_id = Uuid::now_v7();
    let user_id = Uuid::now_v7();
    let username = format!("backup-operator-{suffix}");
    sqlx::query("INSERT INTO rbac_role (id,name,description) VALUES ($1,$2,NULL)")
        .bind(role_id)
        .bind(&username)
        .execute(&db)
        .await?;
    sqlx::query("INSERT INTO identity_user (id,username,email,status,auth_source) VALUES ($1,$2,$3,'active','local')")
        .bind(user_id)
        .bind(&username)
        .bind(format!("{username}@test.local"))
        .execute(&db)
        .await?;
    sqlx::query("INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) SELECT $1,c.password_hash,now() FROM auth_user_credential c JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2")
        .bind(user_id)
        .bind(common::TEST_ADMIN_USERNAME)
        .execute(&db)
        .await?;
    sqlx::query(
        "INSERT INTO rbac_role_assignment (id,user_id,group_id,role_id) VALUES ($1,$2,NULL,$3)",
    )
    .bind(Uuid::now_v7())
    .bind(user_id)
    .bind(role_id)
    .execute(&db)
    .await?;
    let policy_body = json!({
        "name": format!("backup-operator-{suffix}"),
        "description": null,
        "effect": "allow",
        "actions": ["READ", "UPDATE"],
        "resource_types": ["BACKUP"],
        "constraints": null,
        "subjects": [format!("role:{role_id}")],
        "resources": ["*"],
        "enabled": true
    })
    .to_string();
    let (status, body) = common::request(
        &app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(&policy_body),
        Some(&admin),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    let operator = common::login_and_get_cookie(&app, &username, common::TEST_ADMIN_PASSWORD)
        .await
        .ok_or("backup operator login failed")?;
    // Positive control: the operator's own BACKUP grant is live, so the refusal
    // below is the added authority gate and not a missing base permission.
    let export_body = json!({
        "includeSecrets": false,
        "selection": { "tables": ["identity_user"] }
    })
    .to_string();
    let (status, body) = common::request(
        &app,
        "POST",
        EXPORT_PATH,
        Some(&export_body),
        Some(&operator),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let before = access_row_counts(&db).await?;

    // Applying a restore of access tables is refused before the engine runs.
    let apply_body = import_body(&archive, false);
    let (status, body) = common::request(
        &app,
        "POST",
        IMPORT_PATH,
        Some(&apply_body),
        Some(&operator),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );

    // The dry-run guard is the same unconditional authority check, not a
    // payload-selected table heuristic.
    let preview_body = import_body(&archive, true);
    let (status, body) = common::request(
        &app,
        "POST",
        IMPORT_PATH,
        Some(&preview_body),
        Some(&operator),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(
        access_row_counts(&db).await?,
        before,
        "denied restore requests wrote access rows"
    );

    // The full administrator keeps the intended restore path and reaches the
    // engine's preview without changing access rows.
    let (status, body) =
        common::request(&app, "POST", IMPORT_PATH, Some(&preview_body), Some(&admin)).await?;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let summary: Value = serde_json::from_slice(&body)?;
    assert_eq!(summary["applied"], false);
    assert_eq!(summary["mode"], "selective");
    assert_eq!(summary["plan"]["dryRun"], true);
    assert_eq!(summary["plan"]["tableCount"], 3);
    assert_eq!(
        access_row_counts(&db).await?,
        before,
        "restore preview wrote access rows"
    );
    Ok(())
}
