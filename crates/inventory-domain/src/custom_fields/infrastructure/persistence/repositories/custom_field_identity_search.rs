//! Bounded identity projections of the two Custom Fields catalogs for portal search.
//!
//! The definition catalog and the choice-set catalog are admin-managed inventory
//! schema metadata: their read owner is the collection-wide
//! `ResourceType::Inventory` `Read` gate the list routes already apply, and
//! neither table carries a visibility column of its own. Only the identity an
//! operator sees in those lists leaves this module — a definition's own `name`,
//! `label` and `group_name`, a choice set's own `name` and `description`. A
//! definition's `description`, `default_value`, `validation_regex`,
//! `validation_schema`, `related_object_filter`, a choice set's `extra_choices`
//! and `choice_colors`, and every per-entity custom-field value stay outside the
//! query, so portal search can neither admit nor quote them.
//!
//! Host-context definitions the caller may not see are passed in as
//! `excluded_ids`. That is a row restriction the list route derives from
//! Inventory grants; this module never re-derives and never widens it.
//!
//! Every term must occur in one of the approved columns — the inventory
//! dataset's all-terms rule — while the columns of one term are alternatives, so
//! a multi-word query narrows instead of widening. One statement selects
//! `offset + limit` rows in the canonical portal label order and counts the whole
//! match set with a window function, so a source's window, its total and the
//! later merge cannot disagree about which record ranks first.
//!
//! Request text is always bound, never interpolated. A validated term is an
//! alphanumeric atom, so it cannot introduce an `ILIKE` wildcard here.

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use crate::config::constants::{MAX_INVENTORY_SEARCH_LIMIT, MAX_INVENTORY_SEARCH_OFFSET};
use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::search::domain::push_label_rank_order_by;

/// Upper bound of one source fetch: the validated portal page window
/// (`offset + limit`), so the source never selects more rows than the merge asks
/// for.
const MAX_IDENTITY_SEARCH_FETCH: i64 =
    (MAX_INVENTORY_SEARCH_OFFSET + MAX_INVENTORY_SEARCH_LIMIT) as i64;

/// Approved search projection of one custom-field definition.
///
/// `description`, `default_value`, `validation_regex`, `validation_schema` and
/// `related_object_filter` are absent by construction: the definition list does
/// not display them and no search may match or quote them.
#[derive(Debug, Clone)]
pub struct CustomFieldDefinitionSearchRecord {
    pub id: Uuid,
    pub name: String,
    pub label: String,
    pub group_name: String,
}

/// Approved search projection of one custom-field choice set.
///
/// `extra_choices` (the choice values and labels) and `choice_colors` are absent
/// by construction: the choice-set list displays only its own name and
/// description.
#[derive(Debug, Clone)]
pub struct CustomFieldChoiceSetSearchRecord {
    pub id: Uuid,
    pub name: String,
    pub description: String,
}

/// Definitions whose own identity matches the request, with the count of the
/// full match set before the window is applied.
///
/// `excluded_ids` are the host-context definitions the caller cannot read; an
/// empty slice means the caller sees every definition.
pub async fn search_definition_identity(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    excluded_ids: &[Uuid],
    limit: i64,
) -> Result<(Vec<CustomFieldDefinitionSearchRecord>, i64), AppError> {
    // A blank request is not a listing: the owner returns nothing rather than
    // walking the table.
    if whole_query.is_empty() || terms.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let limit = limit.clamp(1, MAX_IDENTITY_SEARCH_FETCH);

    let mut builder = QueryBuilder::<Postgres>::new(
        "SELECT cf.id, cf.name, cf.label, cf.group_name, COUNT(*) OVER() AS total_count FROM custom_field cf",
    );
    builder.push(" WHERE (");
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        builder.push("(cf.name ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(" OR cf.label ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(" OR cf.group_name ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(")");
    }
    builder.push(")");
    if !excluded_ids.is_empty() {
        builder.push(" AND cf.id <> ALL(");
        builder.push_bind(excluded_ids.to_vec());
        builder.push(")");
    }
    push_label_rank_order_by(&mut builder, "cf.label", "cf.id", whole_query);
    builder.push(" LIMIT ");
    builder.push_bind(limit);

    let rows = builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    // The window counts the match set before `LIMIT`; an empty page means
    // nothing matched, never that the count is unknown.
    let total = match rows.first() {
        Some(row) => row.try_get("total_count")?,
        None => 0,
    };
    let items = rows
        .iter()
        .map(definition_from_row)
        .collect::<Result<Vec<_>, AppError>>()?;
    Ok((items, total))
}

/// Choice sets whose own identity matches the request, with the count of the
/// full match set before the window is applied.
pub async fn search_choice_set_identity(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    limit: i64,
) -> Result<(Vec<CustomFieldChoiceSetSearchRecord>, i64), AppError> {
    if whole_query.is_empty() || terms.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let limit = limit.clamp(1, MAX_IDENTITY_SEARCH_FETCH);

    let mut builder = QueryBuilder::<Postgres>::new(
        "SELECT id, name, description, COUNT(*) OVER() AS total_count FROM custom_field_choice_set",
    );
    builder.push(" WHERE (");
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        builder.push("(name ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(" OR description ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(")");
    }
    builder.push(")");
    push_label_rank_order_by(&mut builder, "name", "id", whole_query);
    builder.push(" LIMIT ");
    builder.push_bind(limit);

    let rows = builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let total = match rows.first() {
        Some(row) => row.try_get("total_count")?,
        None => 0,
    };
    let items = rows
        .iter()
        .map(choice_set_from_row)
        .collect::<Result<Vec<_>, AppError>>()?;
    Ok((items, total))
}

/// Bound pattern of one validated term.
fn term_pattern(term: &str) -> String {
    format!("%{term}%")
}

fn definition_from_row(row: &PgRow) -> Result<CustomFieldDefinitionSearchRecord, AppError> {
    Ok(CustomFieldDefinitionSearchRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        label: row.try_get("label")?,
        group_name: row.try_get("group_name")?,
    })
}

fn choice_set_from_row(row: &PgRow) -> Result<CustomFieldChoiceSetSearchRecord, AppError> {
    Ok(CustomFieldChoiceSetSearchRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
    })
}
