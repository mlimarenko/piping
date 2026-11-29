//! PIP-678: a cascaded junction delete must keep the true owner preimage.
//!
//! Migration 0049 replaces only `sync_capture_inventory_row`, so a journal row
//! first created by the junction capture (the owner row is already absent during
//! the `ON DELETE CASCADE`) receives the parent's real preimage while the stored
//! row still has neither a preimage nor a final state. Every case drives the
//! production `inventory_tag` / `inventory_tag_object_type` tables and their
//! installed capture triggers through direct SQL with `native` provenance, then
//! reads the committed `sync_captured_change` row for `extras.tags`.
//!
//! Cases:
//! 1. create + scope + delete in one transaction stays `noop` with a real
//!    junction delta.
//! 2. delete in a second transaction keeps the true preimage: `delete`.
//! 3. a membership-only scope insert is `update`, not a lost preimage.
//! 4. a rename committed earlier is the preimage of the later delete.
//! 5. a membership edit before the delete does not disturb the delete preimage.
//! 6. one multirow `INSERT ... ON CONFLICT` keeps per-row `insert`/`update`.
//! 7. negative control: the 0049 fill condition requires an empty stored final
//!    state, so create + scope + delete stays `noop`.
//!
//! Every case is `#[ignore]`, needs an owned PostgreSQL and Redis fixture, and
//! assumes the documented backend suite command (`--test-threads=1`).

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use common::unique_suffix;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(sqlx::FromRow)]
struct CapturedChange {
    operation: String,
    first_preimage: Option<Value>,
    final_state: Option<Value>,
    junction_preimages: Value,
    junction_final_states: Value,
    has_junction_changes: bool,
    junction_preimages_has_object_types: bool,
}

async fn content_type_id(pool: &PgPool, app_label: &str, model: &str) -> TestResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
    )
    .bind(app_label)
    .bind(model)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Start a transaction that declares native provenance, so 0048's capture
/// triggers record the writes. `piping.inventory_actor` stays unset on purpose:
/// the preimage fix must not depend on attribution.
async fn begin_native(pool: &PgPool) -> TestResult<Transaction<'_, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL piping.inventory_origin = 'native'")
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}

async fn insert_tag(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    name: &str,
    slug: &str,
) -> TestResult {
    sqlx::query("INSERT INTO inventory_tag (id, name, slug) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(name)
        .bind(slug)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn add_scope(
    tx: &mut Transaction<'_, Postgres>,
    tag: Uuid,
    content_type: Uuid,
) -> TestResult {
    sqlx::query("INSERT INTO inventory_tag_object_type (tag_id, content_type_id) VALUES ($1, $2)")
        .bind(tag)
        .bind(content_type)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn remove_scope(
    tx: &mut Transaction<'_, Postgres>,
    tag: Uuid,
    content_type: Uuid,
) -> TestResult {
    sqlx::query("DELETE FROM inventory_tag_object_type WHERE tag_id = $1 AND content_type_id = $2")
        .bind(tag)
        .bind(content_type)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn delete_tag(tx: &mut Transaction<'_, Postgres>, tag: Uuid) -> TestResult {
    sqlx::query("DELETE FROM inventory_tag WHERE id = $1")
        .bind(tag)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The capture triggers key the journal on `pg_current_xact_id()`, so the same
/// expression identifies the written rows of this transaction.
async fn current_transaction_id(tx: &mut Transaction<'_, Postgres>) -> TestResult<i64> {
    let id: i64 = sqlx::query_scalar("SELECT pg_current_xact_id()::text::bigint")
        .fetch_one(&mut **tx)
        .await?;
    Ok(id)
}

async fn captured_change_for(
    pool: &PgPool,
    source_entity: &str,
    transaction_id: i64,
    local_id: Uuid,
) -> TestResult<CapturedChange> {
    let row: CapturedChange = sqlx::query_as(
        "SELECT operation, first_preimage, final_state, junction_preimages, junction_final_states, \
                has_junction_changes, \
                junction_preimages ? 'object_types' AS junction_preimages_has_object_types \
         FROM sync_captured_change \
         WHERE transaction_id = $1 AND source_entity = $2 AND local_id = $3",
    )
    .bind(transaction_id)
    .bind(source_entity)
    .bind(local_id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

async fn captured_change(
    pool: &PgPool,
    transaction_id: i64,
    tag: Uuid,
) -> TestResult<CapturedChange> {
    captured_change_for(pool, "extras.tags", transaction_id, tag).await
}

/// Remaining tags of a case are deleted through native-provenance capture, then
/// `isolated_app::shutdown` drops the whole fixture database.
async fn delete_tags(pool: &PgPool, tags: &[Uuid]) -> TestResult {
    let mut tx = begin_native(pool).await?;
    sqlx::query("DELETE FROM inventory_tag WHERE id = ANY($1)")
        .bind(tags)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

fn field<'a>(value: &'a Option<Value>, key: &str) -> Option<&'a str> {
    value.as_ref()?.get(key)?.as_str()
}

/// The stored `object_types` membership set as sorted ids.
fn members(value: &Value) -> Vec<String> {
    let mut ids: Vec<String> = value
        .get("object_types")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

fn sorted(ids: [&Uuid; 2]) -> Vec<String> {
    let mut values: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
    values.sort();
    values
}

fn assert_create_delete_noop(row: &CapturedChange) {
    assert_eq!(
        row.operation, "noop",
        "a row created and deleted in one transaction must not be published"
    );
    assert!(
        row.first_preimage.is_none(),
        "the transaction began without the owner row"
    );
    assert!(row.final_state.is_none(), "the owner row is gone");
    assert!(
        !row.has_junction_changes,
        "the net membership is unchanged from the empty transaction start"
    );
    assert_eq!(
        members(&row.junction_preimages),
        Vec::<String>::new(),
        "the transaction started with no memberships"
    );
    assert_eq!(
        members(&row.junction_final_states),
        Vec::<String>::new(),
        "the final membership is empty"
    );
}

/// A created tag survives the whole create+scope+delete transaction only as a
/// `noop` journal row: the row existed inside the transaction, so 0049 must not
/// fill a preimage from it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn create_scope_and_delete_in_one_transaction_stays_noop() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_create_delete", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-cap-cd-{suffix}");
    let slug = format!("pip678-cap-cd-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    delete_tag(&mut tx, tag).await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, transaction_id, tag).await?;
    assert_create_delete_noop(&row);
    assert_eq!(
        members(&row.junction_final_states),
        Vec::<String>::new(),
        "the cascaded scope is gone from the final state"
    );

    delete_tags(&pool, &[tag]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The reported defect: the cascade created the journal row first, so 0048
/// classified the later delete as `noop` with a NULL preimage.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn delete_in_a_second_transaction_keeps_the_true_preimage() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_sep_delete", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-cap-sd-{suffix}");
    let slug = format!("pip678-cap-sd-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    let created_transaction = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    delete_tag(&mut tx, tag).await?;
    let delete_transaction = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let created = captured_change(&pool, created_transaction, tag).await?;
    assert_eq!(created.operation, "insert", "the create is its own change");

    let row = captured_change(&pool, delete_transaction, tag).await?;
    assert_eq!(row.operation, "delete", "the delete is published as delete");
    assert!(
        row.first_preimage.is_some(),
        "the true owner preimage is restored"
    );
    assert!(row.final_state.is_none(), "the owner row is gone");
    assert!(row.has_junction_changes, "the cascaded scope changed");
    assert!(
        row.junction_preimages_has_object_types,
        "junction_preimages ? 'object_types'"
    );
    assert_eq!(
        field(&row.first_preimage, "slug"),
        Some(slug.as_str()),
        "the preimage is the deleted tag"
    );
    assert_eq!(
        field(&row.first_preimage, "name"),
        Some(name.as_str()),
        "the preimage carries the deleted name"
    );

    delete_tags(&pool, &[tag]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A scope added to an existing tag is a membership-only edit: `update`, with
/// both the preimage and the final state intact.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn membership_only_scope_insert_is_an_update() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_membership", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-cap-mm-{suffix}");
    let slug = format!("pip678-cap-mm-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;
    let role = content_type_id(&pool, "dcim", "devicerole").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    add_scope(&mut tx, tag, role).await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, transaction_id, tag).await?;
    assert_eq!(row.operation, "update", "the membership set grew");
    assert!(row.first_preimage.is_some(), "the tag existed before");
    assert!(row.final_state.is_some(), "the tag still exists");
    assert_eq!(
        field(&row.first_preimage, "slug"),
        Some(slug.as_str()),
        "the preimage is the untouched tag row"
    );
    assert_eq!(
        field(&row.final_state, "slug"),
        Some(slug.as_str()),
        "the final state is the untouched tag row"
    );
    assert_eq!(
        members(&row.junction_preimages),
        vec![site.to_string()],
        "the preimage is the membership before the insert"
    );
    assert_eq!(
        members(&row.junction_final_states),
        sorted([&site, &role]),
        "the final membership holds both scopes"
    );

    delete_tags(&pool, &[tag]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Cross-transaction control: the preimage of the delete comes from the start of
/// the delete transaction, not from the state the tag had when first captured.
/// The same-transaction update+delete case is separate below.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn rename_before_delete_is_the_delete_preimage() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_rename_delete", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-cap-rd-{suffix}");
    let slug = format!("pip678-cap-rd-{suffix}");
    let renamed = format!("pip678-cap-rd-renamed-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;
    let role = content_type_id(&pool, "dcim", "devicerole").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    sqlx::query("UPDATE inventory_tag SET name = $2 WHERE id = $1")
        .bind(tag)
        .bind(&renamed)
        .execute(&mut *tx)
        .await?;
    remove_scope(&mut tx, tag, site).await?;
    add_scope(&mut tx, tag, role).await?;
    let update_transaction = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let update = captured_change(&pool, update_transaction, tag).await?;
    assert_eq!(update.operation, "update", "the rename and scope change");

    let mut tx = begin_native(&pool).await?;
    delete_tag(&mut tx, tag).await?;
    let delete_transaction = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, delete_transaction, tag).await?;
    assert_eq!(row.operation, "delete", "the delete is published as delete");
    assert_eq!(
        field(&row.first_preimage, "name"),
        Some(renamed.as_str()),
        "the preimage is the name at the start of the delete transaction"
    );
    assert_ne!(
        field(&row.first_preimage, "name"),
        Some(name.as_str()),
        "the preimage is not the pre-rename original"
    );
    assert_eq!(
        field(&row.first_preimage, "slug"),
        Some(slug.as_str()),
        "the identity is unchanged"
    );
    assert!(row.final_state.is_none(), "the owner row is gone");
    assert!(row.has_junction_changes, "the remaining scope cascaded");
    assert!(
        row.junction_preimages_has_object_types,
        "junction_preimages ? 'object_types'"
    );

    delete_tags(&pool, &[tag]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Cross-transaction control: a membership edit committed earlier must not
/// consume or corrupt the preimage of the later delete. The same-transaction
/// membership-edit+delete case is separate below.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn membership_edit_before_delete_keeps_the_delete_preimage() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_scope_del", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-cap-se-{suffix}");
    let slug = format!("pip678-cap-se-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;
    let role = content_type_id(&pool, "dcim", "devicerole").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    add_scope(&mut tx, tag, role).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    remove_scope(&mut tx, tag, site).await?;
    let edit_transaction = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let edit = captured_change(&pool, edit_transaction, tag).await?;
    assert_eq!(edit.operation, "update", "the membership set shrank");
    assert_eq!(
        members(&edit.junction_final_states),
        vec![role.to_string()],
        "only the remaining scope is final"
    );

    let mut tx = begin_native(&pool).await?;
    delete_tag(&mut tx, tag).await?;
    let delete_transaction = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, delete_transaction, tag).await?;
    assert_eq!(row.operation, "delete", "the delete is published as delete");
    assert_eq!(
        field(&row.first_preimage, "name"),
        Some(name.as_str()),
        "the true preimage survives the earlier membership edit"
    );
    assert_eq!(
        field(&row.first_preimage, "slug"),
        Some(slug.as_str()),
        "the true preimage is the deleted tag"
    );
    assert!(row.final_state.is_none(), "the owner row is gone");
    assert!(row.has_junction_changes, "the remaining scope cascaded");

    delete_tags(&pool, &[tag]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// One multirow `INSERT ... ON CONFLICT` writes one new and one existing tag;
/// each journal row keeps its own identity and its own insert/update verdict.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn multirow_upsert_keeps_rows_isolated() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_upsert", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let existing = Uuid::now_v7();
    let existing_name = format!("pip678-cap-up-old-{suffix}");
    let existing_slug = format!("pip678-cap-up-old-{suffix}");
    let updated_name = format!("pip678-cap-up-new-{suffix}");
    let inserted = Uuid::now_v7();
    let inserted_name = format!("pip678-cap-up-add-{suffix}");
    let inserted_slug = format!("pip678-cap-up-add-{suffix}");
    let conflict_slot = Uuid::now_v7();

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, existing, &existing_name, &existing_slug).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    sqlx::query(
        "INSERT INTO inventory_tag (id, name, slug) VALUES ($1, $2, $3), ($4, $5, $6) \
         ON CONFLICT (slug) DO UPDATE SET name = EXCLUDED.name",
    )
    .bind(inserted)
    .bind(&inserted_name)
    .bind(&inserted_slug)
    .bind(conflict_slot)
    .bind(&updated_name)
    .bind(&existing_slug)
    .execute(&mut *tx)
    .await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_captured_change \
         WHERE transaction_id = $1 AND source_entity = 'extras.tags'",
    )
    .bind(transaction_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(rows, 2, "one journal row per tag, no coalescing");

    let created = captured_change(&pool, transaction_id, inserted).await?;
    assert_eq!(created.operation, "insert", "the new tag is an insert");
    assert!(
        created.first_preimage.is_none(),
        "the new tag has no preimage"
    );
    assert_eq!(
        field(&created.final_state, "id"),
        Some(inserted.to_string().as_str()),
        "the inserted row is not mixed with the conflicting row"
    );
    assert_eq!(
        field(&created.final_state, "slug"),
        Some(inserted_slug.as_str()),
        "the inserted row keeps its own slug"
    );
    assert_eq!(
        field(&created.final_state, "name"),
        Some(inserted_name.as_str()),
        "the inserted row keeps its own name"
    );

    let updated = captured_change(&pool, transaction_id, existing).await?;
    assert_eq!(
        updated.operation, "update",
        "the conflicted tag is an update"
    );
    assert_eq!(
        field(&updated.first_preimage, "id"),
        Some(existing.to_string().as_str()),
        "the update preimage is the existing tag"
    );
    assert_eq!(
        field(&updated.first_preimage, "name"),
        Some(existing_name.as_str()),
        "the update preimage keeps the original name"
    );
    assert_eq!(
        field(&updated.final_state, "id"),
        Some(existing.to_string().as_str()),
        "the update final state keeps the existing identity"
    );
    assert_eq!(
        field(&updated.final_state, "name"),
        Some(updated_name.as_str()),
        "the update final state carries the new name"
    );
    assert_eq!(
        field(&updated.final_state, "slug"),
        Some(existing_slug.as_str()),
        "the conflicting insert did not create a second slug"
    );

    delete_tags(&pool, &[existing, inserted]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Negative control for the 0049 condition: the fill requires a stored row with
/// neither preimage nor final state. Here the scope is deleted explicitly while
/// the tag still exists, so the row keeps the tag's final state and must stay
/// `noop` even though the junction sets differ.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn explicit_scope_delete_before_tag_delete_stays_noop() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_noop_ctl", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-cap-ctl-{suffix}");
    let slug = format!("pip678-cap-ctl-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    remove_scope(&mut tx, tag, site).await?;
    delete_tag(&mut tx, tag).await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, transaction_id, tag).await?;
    assert_create_delete_noop(&row);
    assert_eq!(
        members(&row.junction_preimages),
        Vec::<String>::new(),
        "the scope was added and removed inside the transaction, so it was not a transaction-start membership"
    );
    assert_eq!(
        members(&row.junction_final_states),
        Vec::<String>::new(),
        "the final membership is empty"
    );

    delete_tags(&pool, &[tag]).await?;
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A row update earlier in the same transaction must not replace the true
/// pre-transaction owner preimage that the guarded ON CONFLICT branch preserves.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn row_update_then_delete_same_transaction_keeps_original_preimage() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_row_update", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let original = format!("pip678-row-original-{suffix}");
    let renamed = format!("pip678-row-renamed-{suffix}");
    let slug = format!("pip678-row-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &original, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    sqlx::query("UPDATE inventory_tag SET name = $2 WHERE id = $1")
        .bind(tag)
        .bind(&renamed)
        .execute(&mut *tx)
        .await?;
    delete_tag(&mut tx, tag).await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, transaction_id, tag).await?;
    assert_eq!(row.operation, "delete");
    assert_eq!(
        field(&row.first_preimage, "name"),
        Some(original.as_str()),
        "the pre-transaction name survives an earlier same-transaction update"
    );
    assert!(row.final_state.is_none(), "the owner row is gone");
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A junction edit earlier in the same transaction must not replace the true
/// pre-transaction membership set; the delete still carries the original set.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn membership_edit_then_delete_same_transaction_keeps_original_scope() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_scope_edit", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tag = Uuid::now_v7();
    let name = format!("pip678-scope-{suffix}");
    let slug = format!("pip678-scope-{suffix}");
    let site = content_type_id(&pool, "dcim", "site").await?;
    let role = content_type_id(&pool, "dcim", "devicerole").await?;

    let mut tx = begin_native(&pool).await?;
    insert_tag(&mut tx, tag, &name, &slug).await?;
    add_scope(&mut tx, tag, site).await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    remove_scope(&mut tx, tag, site).await?;
    add_scope(&mut tx, tag, role).await?;
    delete_tag(&mut tx, tag).await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change(&pool, transaction_id, tag).await?;
    assert_eq!(row.operation, "delete");
    assert_eq!(field(&row.first_preimage, "name"), Some(name.as_str()));
    assert!(row.final_state.is_none(), "the owner row is gone");
    assert!(row.has_junction_changes);
    assert_eq!(
        members(&row.junction_preimages),
        vec![site.to_string()],
        "the transaction-start scope, not the intermediate role scope"
    );
    assert_eq!(
        members(&row.junction_final_states),
        Vec::<String>::new(),
        "the cascade removed the final scope"
    );
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A remote-side content-type cascade leaves the custom-field owner alive; the
/// junction change must be a live-owner `update`, not a delete or a lost row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn live_owner_remote_cascade_is_an_update() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_remote", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let content_type = Uuid::now_v7();
    let field = Uuid::now_v7();
    let field_name = format!("pip678_remote_{suffix}");

    let mut tx = begin_native(&pool).await?;
    sqlx::query(
        "INSERT INTO inventory_content_type (id, app_label, model) VALUES ($1, 'pip678', $2)",
    )
    .bind(content_type)
    .bind(format!("remote_{suffix}"))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field (id, name, label, field_type) VALUES ($1, $2, $2, 'text')",
    )
    .bind(field)
    .bind(&field_name)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type (custom_field_id, content_type_id) VALUES ($1, $2)",
    )
    .bind(field)
    .bind(content_type)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    sqlx::query("DELETE FROM inventory_content_type WHERE id = $1")
        .bind(content_type)
        .execute(&mut *tx)
        .await?;
    let transaction_id = current_transaction_id(&mut tx).await?;
    tx.commit().await?;

    let row = captured_change_for(&pool, "extras.custom-fields", transaction_id, field).await?;
    assert_eq!(row.operation, "update");
    assert!(
        row.first_preimage.is_some(),
        "the live owner preimage remains"
    );
    assert!(row.final_state.is_some(), "the live owner still exists");
    assert!(row.has_junction_changes);
    assert_eq!(
        members(&row.junction_preimages),
        vec![content_type.to_string()]
    );
    assert_eq!(members(&row.junction_final_states), Vec::<String>::new());
    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The three DEFERRABLE NO ACTION owners must keep their existing refusal: the
/// parent delete and its capture row roll back together, so no `delete` journal
/// row is committed for a contact that still has a group membership.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn no_action_parent_delete_rolls_back_without_capture() -> TestResult {
    let harness = isolated_app::harness("pip678_cap_no_action", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let contact = Uuid::now_v7();
    let group = Uuid::now_v7();

    let mut tx = begin_native(&pool).await?;
    sqlx::query(
        "INSERT INTO tenancy_contact \
         (id, custom_field_data, name, title, phone, email, address, comments, link, description) \
         VALUES ($1, '{}'::jsonb, $2, '', '', '', '', '', '', '')",
    )
    .bind(contact)
    .bind(format!("pip678-contact-{suffix}"))
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO tenancy_contactgroup \
         (id, custom_field_data, name, slug, description, lft, rght, tree_id, level, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', 1, 2, 1, 0, '')",
    )
    .bind(group)
    .bind(format!("pip678-group-{suffix}"))
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO tenancy_contact_groups (contact_id, contactgroup_id) VALUES ($1, $2)")
        .bind(contact)
        .bind(group)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let mut tx = begin_native(&pool).await?;
    sqlx::query("DELETE FROM tenancy_contact WHERE id = $1")
        .bind(contact)
        .execute(&mut *tx)
        .await?;
    assert!(
        tx.commit().await.is_err(),
        "NO ACTION membership must refuse the parent delete"
    );
    let committed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sync_captured_change \
         WHERE source_entity = 'tenancy.contacts' AND local_id = $1 \
           AND operation = 'delete'",
    )
    .bind(contact)
    .fetch_one(&pool)
    .await?;
    assert_eq!(committed, 0, "the refused delete commits no capture row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}
