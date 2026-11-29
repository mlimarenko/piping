//! Bounded identity projection of `connconf_record` for portal search.
//!
//! The provider's `Read ConfigContext` gate is the whole authorization this table
//! has, so the query carries no second visibility predicate. Only the record's own
//! operator metadata leaves this module: `name`, `description` and `protocol`.
//! `params` (host, port, URL, credential references), `custom_field_data` and the
//! credential bindings of `connection_config:record` are never selected, matched,
//! ranked or quoted, and `base_record_id` is not joined, so a parent profile's
//! name cannot leak through a child.
//!
//! Every term must occur in one of the approved columns — the inventory dataset's
//! all-terms rule — while the columns of one term are alternatives, so a
//! multi-word query narrows instead of widening. One statement selects
//! `offset + limit` rows in the canonical portal label order and counts the whole
//! match set with a window function, so this source's window, its total and the
//! later merge cannot disagree about which record ranks first.
//!
//! Request text is always bound, never interpolated. A validated term is an
//! alphanumeric atom, so it cannot introduce an `ILIKE` wildcard here.

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row};
use uuid::Uuid;

use piping_inventory_domain::config::constants::{
    MAX_INVENTORY_SEARCH_LIMIT, MAX_INVENTORY_SEARCH_OFFSET,
};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::search::domain::push_label_rank_order_by;

/// Upper bound of one source fetch: the validated portal page window
/// (`offset + limit`), so the source never selects more rows than the merge asks
/// for.
const MAX_IDENTITY_SEARCH_FETCH: i64 =
    (MAX_INVENTORY_SEARCH_OFFSET + MAX_INVENTORY_SEARCH_LIMIT) as i64;

/// Approved search projection of one connection-config record.
///
/// The record's `params`, `custom_field_data`, credential references and
/// `base_record_id` are absent by construction, so portal search cannot match,
/// rank or quote them.
#[derive(Debug, Clone)]
pub(crate) struct ConnConfRecordSearchRecord {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) protocol: String,
}

/// Records whose own identity matches the request, with the count of the full
/// match set before the window is applied.
pub(crate) async fn search_identity(
    pool: &PgPool,
    whole_query: &str,
    terms: &[String],
    limit: i64,
) -> Result<(Vec<ConnConfRecordSearchRecord>, i64), AppError> {
    // A blank request is not a listing: the owner returns nothing rather than
    // walking the table.
    if whole_query.is_empty() || terms.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let limit = limit.clamp(1, MAX_IDENTITY_SEARCH_FETCH);

    let mut builder = QueryBuilder::<Postgres>::new(
        "SELECT id, name, description, protocol, COUNT(*) OVER() AS total_count FROM connconf_record",
    );
    push_identity_search(&mut builder, terms);
    push_label_rank_order_by(&mut builder, "name", "id", whole_query);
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
        .map(record_from_row)
        .collect::<Result<Vec<_>, AppError>>()?;
    Ok((items, total))
}

/// Adds the identity predicate of the portal-search connection-config source.
///
/// The columns are the record's own approved metadata (`name`, `description`,
/// `protocol`). Every term must occur in one of them, and the columns of a single
/// term are alternatives, so a multi-word query narrows instead of widening.
/// `params`, `custom_field_data`, credential bindings and the base record stay
/// outside the predicate.
fn push_identity_search(builder: &mut QueryBuilder<Postgres>, terms: &[String]) {
    builder.push(" WHERE (");
    for (index, term) in terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        builder.push("(name ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(" OR description ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(" OR protocol ILIKE ");
        builder.push_bind(term_pattern(term));
        builder.push(")");
    }
    builder.push(")");
}

/// Bound pattern of one validated term.
fn term_pattern(term: &str) -> String {
    format!("%{term}%")
}

fn record_from_row(row: &PgRow) -> Result<ConnConfRecordSearchRecord, AppError> {
    Ok(ConnConfRecordSearchRecord {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        protocol: row.try_get("protocol")?,
    })
}
