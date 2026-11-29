//! Bounded identity search of the playbook list owners.
//!
//! One query per source: the owner's own table, its display label column, the
//! shared portal record order and a window count of the full match set. Request
//! text is bound, never interpolated, and a source selects only its id and
//! label — never a run payload, console line, artifact body, project file,
//! schedule override or secret value.
//!
//! The order comes from `search::domain::record` so one source's own fetch bound
//! and the later merge cannot disagree about which record ranks first.

use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder};

use super::row_mappers::read;
use super::sql_strings::PLAYBOOK_PRINCIPAL_ROWS;
use super::{PlaybookIdentitySearch, PlaybookIdentitySearchItem};
use piping_inventory_domain::config::constants::{
    MAX_INVENTORY_SEARCH_LIMIT, MAX_INVENTORY_SEARCH_OFFSET,
};
use piping_inventory_domain::errors::{AppError, classify_sqlx_error_owned};
use piping_inventory_domain::search::domain::push_label_rank_order_by;

/// Upper bound of one source fetch: the validated portal-search page window
/// (`offset + limit`), so no source selects more rows than the merge asks for.
const MAX_IDENTITY_SEARCH_FETCH: i64 =
    (MAX_INVENTORY_SEARCH_OFFSET + MAX_INVENTORY_SEARCH_LIMIT) as i64;

/// Trusted compile-time SQL of one playbook identity-search source.
struct Source {
    /// The list owner's table.
    table: &'static str,
    /// Display label the record is found and ranked by.
    label_sql: &'static str,
    /// Id column, the ranking tiebreak.
    id_sql: &'static str,
    /// Owner-specific row restriction, applied before counting and paging.
    row_predicate: Option<&'static str>,
}

const PROJECT_SOURCE: Source = Source {
    table: "playbook_project",
    label_sql: "name",
    id_sql: "id",
    row_predicate: None,
};

const JOB_TEMPLATE_SOURCE: Source = Source {
    table: "playbook_job_template",
    label_sql: "name",
    id_sql: "id",
    row_predicate: None,
};

const SCHEDULE_SOURCE: Source = Source {
    table: "playbook_schedule",
    label_sql: "name",
    id_sql: "id",
    row_predicate: None,
};

const EXECUTION_ENVIRONMENT_SOURCE: Source = Source {
    table: "playbook_execution_environment",
    label_sql: "name",
    id_sql: "id",
    row_predicate: None,
};

const TARGET_SET_SOURCE: Source = Source {
    table: "playbook_target_set",
    label_sql: "name",
    id_sql: "id",
    row_predicate: None,
};

/// One identity source whose searchable text is not its display label.
///
/// A run has no name: its label is the short form of its own identifier, while
/// the only thing a caller may search is that identifier. A service principal is
/// labelled by its name but also publishes an operator description. Neither
/// shape fits [`Source`], and neither ever matches console output, events,
/// artifacts or a payload.
struct IdentitySource {
    /// The owner's table, with an optional trusted join for the label.
    table: &'static str,
    /// Display label the record is ranked and shown by.
    label_sql: &'static str,
    /// Approved text the query terms must match. Never the label by accident.
    match_sql: &'static str,
    /// Id column, the ranking tiebreak.
    id_sql: &'static str,
    /// Own parent-group column of a run, exposed as the destination focus.
    group_id_sql: Option<&'static str>,
}

const SERVICE_PRINCIPAL_SOURCE: IdentitySource = IdentitySource {
    table: PLAYBOOK_PRINCIPAL_ROWS,
    label_sql: "name",
    match_sql: "name || ' ' || COALESCE(description, '')",
    id_sql: "id",
    group_id_sql: None,
};

/// Run groups: own identifier only.
///
/// The label is the short id; the client localizes the generic noun from the
/// record type. No project join: a caller who may read a run group is not
/// necessarily allowed to read the project, and a parent label would leak it.
const RUN_GROUP_SOURCE: IdentitySource = IdentitySource {
    table: "playbook_run_group",
    label_sql: "substr(id::text, 1, 8)",
    match_sql: "id::text",
    id_sql: "id",
    group_id_sql: None,
};

/// Runs: own identifier only, with their own `run_group_id` as the focus.
const RUN_SOURCE: IdentitySource = IdentitySource {
    table: "playbook_run",
    label_sql: "substr(id::text, 1, 8)",
    match_sql: "id::text",
    id_sql: "id",
    group_id_sql: Some("run_group_id"),
};

/// Assignments: the operator name when it exists, otherwise the assignment's own
/// identifier and typed scope.
///
/// The list shows assignments without a name, so excluding them would drop real
/// records. The searchable text is own metadata only — name, id, scope kind and
/// scope id — never the job template, target set or linked scope label, which
/// belong to other records with their own gates.
const ASSIGNMENT_SOURCE: IdentitySource = IdentitySource {
    table: "playbook_assignment",
    label_sql: "COALESCE(name, substr(id::text, 1, 8))",
    match_sql: "COALESCE(name, '') || ' ' || id::text || ' ' || scope_kind || COALESCE(' ' || scope_id::text, '')",
    id_sql: "id",
    group_id_sql: None,
};

/// Playbook projects whose name matches the request, with the match count.
pub(super) async fn projects(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search(pool, &PROJECT_SOURCE, request).await
}

/// Job templates whose name matches the request, with the match count.
pub(super) async fn job_templates(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search(pool, &JOB_TEMPLATE_SOURCE, request).await
}

/// Schedules whose name matches the request, with the match count.
pub(super) async fn schedules(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search(pool, &SCHEDULE_SOURCE, request).await
}

/// Execution environments whose name matches the request, with the count.
pub(super) async fn execution_environments(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search(pool, &EXECUTION_ENVIRONMENT_SOURCE, request).await
}

/// Target sets whose name matches the request, with the match count.
pub(super) async fn target_sets(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search(pool, &TARGET_SET_SOURCE, request).await
}

/// Named and unnamed assignments whose own identity matches the request.
pub(super) async fn assignments(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search_identity(pool, &ASSIGNMENT_SOURCE, request).await
}

/// Service principals whose name or description matches the request.
pub(super) async fn service_principals(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search_identity(pool, &SERVICE_PRINCIPAL_SOURCE, request).await
}

/// Run groups whose stable identifier matches the request.
///
/// Only the identifier is matched. A group carries no operator-written name, and
/// its history text — events, console output, artifacts — is outside identity
/// search, so a project or status word must not pull the whole history into the
/// page.
pub(super) async fn run_groups(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search_identity(pool, &RUN_GROUP_SOURCE, request).await
}

/// Runs whose stable identifier matches the request.
pub(super) async fn runs(
    pool: &PgPool,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    search_identity(pool, &RUN_SOURCE, request).await
}

async fn search(
    pool: &PgPool,
    source: &Source,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    // A blank request is not a listing: the owner returns nothing rather than
    // walking its table.
    if request.whole_query.is_empty() || request.terms.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let limit = request.fetch.clamp(1, MAX_IDENTITY_SEARCH_FETCH);
    let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
    builder.push(source.id_sql);
    builder.push(" AS id, ");
    builder.push(source.label_sql);
    builder.push("::text AS label, COUNT(*) OVER() AS total_count FROM ");
    builder.push(source.table);
    match source.row_predicate {
        Some(predicate) => {
            builder.push(" WHERE ");
            builder.push(predicate);
            builder.push(" AND (");
        }
        None => {
            builder.push(" WHERE (");
        }
    }
    for (index, term) in request.terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        builder.push("COALESCE((");
        builder.push(source.label_sql);
        builder.push(")::text, '') ILIKE ");
        builder.push_bind(term_pattern(term));
    }
    builder.push(")");
    push_label_rank_order_by(
        &mut builder,
        source.label_sql,
        source.id_sql,
        &request.whole_query,
    );
    builder.push(" LIMIT ");
    builder.push_bind(limit);
    let rows = builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    // The window function counts the whole match set before `LIMIT`; an empty
    // page means nothing matched, never that the count is unknown.
    let total = match rows.first() {
        Some(row) => read(row, "total_count")?,
        None => 0,
    };
    let items = rows
        .iter()
        .map(item_from_row)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((items, total))
}

/// Bounded search of one [`IdentitySource`]: label, matching text and id.
///
/// The predicate matches `match_sql`, never the label, so a run is found by its
/// identifier and not by a project or status word.
async fn search_identity(
    pool: &PgPool,
    source: &IdentitySource,
    request: &PlaybookIdentitySearch,
) -> Result<(Vec<PlaybookIdentitySearchItem>, i64), AppError> {
    if request.whole_query.is_empty() || request.terms.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let limit = request.fetch.clamp(1, MAX_IDENTITY_SEARCH_FETCH);
    let mut builder = QueryBuilder::<Postgres>::new("SELECT ");
    builder
        .push(source.id_sql)
        .push(" AS id, ")
        .push(source.label_sql)
        .push("::text AS label");
    if let Some(group_id_sql) = source.group_id_sql {
        builder
            .push(", ")
            .push(group_id_sql)
            .push(" AS run_group_id");
    }
    builder
        .push(", COUNT(*) OVER() AS total_count FROM ")
        .push(source.table)
        .push(" WHERE (");
    for (index, term) in request.terms.iter().enumerate() {
        if index > 0 {
            builder.push(" AND ");
        }
        builder.push("COALESCE((");
        builder.push(source.match_sql);
        builder.push(")::text, '') ILIKE ");
        builder.push_bind(term_pattern(term));
    }
    builder.push(")");
    push_label_rank_order_by(
        &mut builder,
        source.label_sql,
        source.id_sql,
        &request.whole_query,
    );
    builder.push(" LIMIT ");
    builder.push_bind(limit);
    let rows = builder
        .build()
        .fetch_all(pool)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let total = match rows.first() {
        Some(row) => read(row, "total_count")?,
        None => 0,
    };
    let items = match source.group_id_sql {
        Some(_) => rows
            .iter()
            .map(item_with_group_from_row)
            .collect::<Result<Vec<_>, _>>()?,
        None => rows
            .iter()
            .map(item_from_row)
            .collect::<Result<Vec<_>, _>>()?,
    };
    Ok((items, total))
}

/// Bound pattern of one validated term.
///
/// A term is an alphanumeric atom of the request (a numeric literal may keep a
/// sign, `.` or `e`), so caller text cannot inject an `ILIKE` wildcard here.
fn term_pattern(term: &str) -> String {
    format!("%{term}%")
}

fn item_from_row(row: &PgRow) -> Result<PlaybookIdentitySearchItem, AppError> {
    Ok(PlaybookIdentitySearchItem {
        id: read(row, "id")?,
        label: read(row, "label")?,
        run_group_id: None,
    })
}

/// Row of a run: the owning run group is the run's own destination focus.
fn item_with_group_from_row(row: &PgRow) -> Result<PlaybookIdentitySearchItem, AppError> {
    Ok(PlaybookIdentitySearchItem {
        id: read(row, "id")?,
        label: read(row, "label")?,
        run_group_id: Some(read(row, "run_group_id")?),
    })
}
