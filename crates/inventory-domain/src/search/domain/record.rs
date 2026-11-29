//! Shared helpers for non-inventory record providers.
//!
//! Every record domain owns its own SQL, permission gate and destinations, but
//! the layered result, the match vocabulary and the ranking between sources are
//! portal-wide. This module is the single owner of those three pieces so a
//! record provider cannot invent a second shape or a different order:
//!
//! - [`record_result`] builds a tagged [`SearchResult`] with a typed record
//!   identity and a semantic destination.
//! - [`record_matches`] classifies term hits with the same precedence and the
//!   same [`SearchMatch`] vocabulary the inventory dataset uses.
//! - [`merge_record_page`] merges per-source pages into one deterministic
//!   ranked page, and [`push_label_rank_order_by`] gives each source the same
//!   order in SQL.
//!
//! Ranking is defined on the record's display label only, using the inventory
//! whole-query precedence: exact value, exact token, token prefix, substring,
//! then a record that matches through a secondary field. A source must select
//! `offset + limit` rows in this order, never `limit`, so merging cannot drop a
//! higher-ranked record that its own page bound kept out of sight.

use std::cmp::Ordering;

use sqlx::{Postgres, QueryBuilder};

use crate::inventory::domain::search::{
    SearchMatchKind, SearchMatchSource, SearchScalar, SearchTerm,
};
use crate::search::domain::result::{
    SearchCategory, SearchDestination, SearchIdentity, SearchMatch, SearchResult,
};

/// Maximum match snippets one record returns. The inventory dataset keeps the
/// same bound per hit.
pub const MAX_RECORD_MATCHES: usize = 4;

/// Longest field value carried in a match snippet, matching the inventory
/// dataset's `left(value, 160)`.
const MAX_MATCH_VALUE_CHARS: usize = 160;

/// One searchable text field of a record.
///
/// `field` is the stable column key, `label_key` is its translation key and
/// `label` is the resolved human field name. The value must already be an
/// approved searchable projection: never a secret, credential, URL with
/// embedded credentials, raw error, log line or provider payload.
#[derive(Debug, Clone, Copy)]
pub struct RecordField<'a> {
    pub field: &'static str,
    pub label_key: &'static str,
    pub label: Option<&'a str>,
    pub value: &'a str,
}

impl<'a> RecordField<'a> {
    pub const fn new(field: &'static str, value: &'a str) -> Self {
        Self {
            field,
            label_key: "",
            label: None,
            value,
        }
    }

    pub const fn labelled(
        field: &'static str,
        label_key: &'static str,
        label: &'a str,
        value: &'a str,
    ) -> Self {
        Self {
            field,
            label_key,
            label: Some(label),
            value,
        }
    }
}

/// Build one non-inventory result with a `domain.record` identity.
///
/// `record_type` is the domain's canonical `domain.record` token (for example
/// `access.user`); `record_id` is its stable opaque id. The label is the
/// resolved record name, so the client can render a hit without a second read.
pub fn record_result(
    category: SearchCategory,
    record_type: &str,
    record_id: impl Into<String>,
    label: impl Into<String>,
    destination: SearchDestination,
    matches: Vec<SearchMatch>,
) -> SearchResult {
    SearchResult {
        category,
        identity: SearchIdentity::Record {
            record_type: record_type.to_owned(),
            record_id: record_id.into(),
            label: label.into(),
        },
        destination,
        matches,
    }
}

/// Classifies `terms` against the approved text fields of one record.
///
/// A field is reported once, with its best-ranked term, and the result keeps
/// the same maximum snippet count as an inventory hit. An empty term list
/// yields no matches: a blank query never turns into a listing of the table.
pub fn record_matches(
    fields: &[RecordField<'_>],
    whole_query: &str,
    terms: &[SearchTerm],
) -> Vec<SearchMatch> {
    if terms.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for field in fields {
        let value = field.value.trim();
        if value.is_empty() {
            continue;
        }
        let Some(rank) = best_text_rank(value, whole_query, terms) else {
            continue;
        };
        matches.push(SearchMatch {
            field: field.field.to_owned(),
            label_key: field.label_key.to_owned(),
            label: field.label.map(str::to_owned),
            value: SearchScalar::Text(truncate_chars(value, MAX_MATCH_VALUE_CHARS)),
            match_kind: match_kind(rank),
            source: SearchMatchSource::Builtin,
            observed_at: None,
            related_object: None,
        });
    }
    matches.sort_by(|left, right| {
        match_kind_rank(&left.match_kind)
            .cmp(&match_kind_rank(&right.match_kind))
            .then_with(|| left.field.cmp(&right.field))
    });
    matches.truncate(MAX_RECORD_MATCHES);
    matches
}

/// Merged page of several record sources.
#[derive(Debug, Clone, Default)]
pub struct RecordSourcePage {
    pub items: Vec<SearchResult>,
    pub total: i64,
}

/// Merges authorized source pages into one ranked, paged result.
///
/// `total` is the sum of the sources' own post-permission counts, so a page
/// bound or a merge never fabricates or loses a total. Items are ordered by
/// [`label_rank`], then label, then record type and id; duplicates (one record
/// reachable through two sources) are removed before paging.
pub fn merge_record_page(
    sources: Vec<RecordSourcePage>,
    whole_query: &str,
    limit: u32,
    offset: u32,
) -> (Vec<SearchResult>, i64) {
    let total = sources
        .iter()
        .fold(0i64, |sum, source| sum.saturating_add(source.total));
    let mut items = sources
        .into_iter()
        .flat_map(|source| source.items)
        .collect::<Vec<_>>();
    items.sort_by(|left, right| compare_results(left, right, whole_query));
    items.dedup_by(|left, right| result_key(left) == result_key(right));
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    let take = usize::try_from(limit).unwrap_or(0);
    let page = items.into_iter().skip(start).take(take).collect();
    (page, total)
}

/// Rank of one display label for the query, 0 (best) to 4 (label misses).
///
/// The rank uses the whole normalized query, exactly like the SQL helper, so
/// the in-memory merge and each source's `ORDER BY` cannot disagree.
pub fn label_rank(label: &str, whole_query: &str) -> u8 {
    let normalized = normalize(label);
    if whole_query.is_empty() {
        return 4;
    }
    if normalized == whole_query {
        return 0;
    }
    let tokens = tokens(&normalized);
    if tokens.iter().any(|token| *token == whole_query) {
        return 1;
    }
    if tokens.iter().any(|token| token.starts_with(whole_query)) {
        return 2;
    }
    if normalized.contains(whole_query) {
        return 3;
    }
    4
}

/// Pushes the canonical record `ORDER BY` for one source.
///
/// `label_sql` and `id_sql` are trusted compile-time column expressions of the
/// repository query. `whole_query` is bound, never interpolated, and repeated
/// for each rank branch. The caller must have already pushed its search
/// predicate and must push `LIMIT`/`OFFSET` after this call so binds stay in
/// order.
///
/// Every branch — and the tiebreak — ranks the *normalized* label, the same
/// string [`normalize`] produces for the in-memory merge: casefolded with the
/// database collation and with whitespace runs collapsed and trimmed. Ranking
/// the raw `lower(label)` instead would let `A  B` and `A Bx` disagree between
/// the source's `LIMIT` window and the merge, and the merge could never recover
/// a row the source had already cut.
pub fn push_label_rank_order_by(
    builder: &mut QueryBuilder<Postgres>,
    label_sql: &'static str,
    id_sql: &'static str,
    whole_query: &str,
) {
    builder.push(" ORDER BY CASE WHEN ");
    push_normalized_label(builder, label_sql);
    builder.push(" = ");
    builder.push_bind(whole_query.to_owned());
    builder.push(" THEN 0 WHEN ");
    builder.push_bind(whole_query.to_owned());
    builder.push(" = ANY(regexp_split_to_array(");
    push_normalized_label(builder, label_sql);
    builder.push(
        ", '[^[:alnum:]]+')) THEN 1 WHEN EXISTS (SELECT 1 FROM unnest(regexp_split_to_array(",
    );
    push_normalized_label(builder, label_sql);
    builder.push(", '[^[:alnum:]]+')) AS label_token WHERE starts_with(label_token, ");
    builder.push_bind(whole_query.to_owned());
    builder.push(")) THEN 2 WHEN strpos(");
    push_normalized_label(builder, label_sql);
    builder.push(", ");
    builder.push_bind(whole_query.to_owned());
    builder.push(") > 0 THEN 3 ELSE 4 END, ");
    push_normalized_label(builder, label_sql);
    builder.push(", ");
    builder.push(id_sql);
}

/// The one label normalization of portal search, in SQL.
///
/// `LOWER` casefolds with the database collation; `regexp_replace` and `btrim`
/// collapse and trim whitespace the way [`normalize`] does. It is pushed in one
/// place so a source's rank, its tiebreak and the merge all read the same key.
fn push_normalized_label(builder: &mut QueryBuilder<Postgres>, label_sql: &'static str) {
    builder.push("btrim(regexp_replace(lower((");
    builder.push(label_sql);
    builder.push(")::text), '[[:space:]]+', ' ', 'g'))");
}

fn compare_results(left: &SearchResult, right: &SearchResult, whole_query: &str) -> Ordering {
    let (left_label, left_type, left_id) = result_key(left);
    let (right_label, right_type, right_id) = result_key(right);
    label_rank(&left_label, whole_query)
        .cmp(&label_rank(&right_label, whole_query))
        .then_with(|| normalize(&left_label).cmp(&normalize(&right_label)))
        .then_with(|| left_type.cmp(&right_type))
        .then_with(|| left_id.cmp(&right_id))
}

fn result_key(result: &SearchResult) -> (String, String, String) {
    match &result.identity {
        SearchIdentity::Record {
            record_type,
            record_id,
            label,
        } => (label.clone(), record_type.clone(), record_id.clone()),
        // Inventory results never travel through a record page; this keeps the
        // helper total without inventing an inventory identity.
        SearchIdentity::Inventory { object, .. } => (
            object.label.clone().unwrap_or_default(),
            object.object_type.clone(),
            object.object_id.to_string(),
        ),
    }
}

fn best_text_rank(value: &str, whole_query: &str, terms: &[SearchTerm]) -> Option<u8> {
    let normalized = normalize(value);
    if whole_query.is_empty() {
        return None;
    }
    let tokens = tokens(&normalized);
    let mut best: Option<u8> = None;
    for term in terms {
        let term = normalize(term.text());
        if term.is_empty() {
            continue;
        }
        let rank = if normalized == whole_query {
            0
        } else if tokens.iter().any(|token| *token == term) {
            1
        } else if tokens.iter().any(|token| token.starts_with(&term)) {
            2
        } else if normalized.contains(&term) {
            3
        } else {
            continue;
        };
        best = Some(best.map_or(rank, |known| known.min(rank)));
    }
    best
}

fn match_kind(rank: u8) -> SearchMatchKind {
    match rank {
        0 => SearchMatchKind::WholeField,
        1 => SearchMatchKind::ExactToken,
        2 => SearchMatchKind::Prefix,
        _ => SearchMatchKind::Substring,
    }
}

fn match_kind_rank(kind: &SearchMatchKind) -> u8 {
    match kind {
        SearchMatchKind::WholeField => 0,
        SearchMatchKind::ExactToken => 1,
        SearchMatchKind::Prefix => 2,
        SearchMatchKind::Substring => 3,
        SearchMatchKind::Filter => 4,
    }
}

fn normalize(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn tokens(normalized: &str) -> Vec<&str> {
    normalized
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect()
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::domain::result::SearchDestination;

    fn terms(raw: &[&str]) -> Vec<SearchTerm> {
        raw.iter()
            .map(|term| SearchTerm::Text((*term).to_owned()))
            .collect()
    }

    fn record(record_type: &str, id: &str, label: &str) -> SearchResult {
        record_result(
            SearchCategory::Access,
            record_type,
            id,
            label,
            SearchDestination::section("access.users", Some(label.to_owned())),
            Vec::new(),
        )
    }

    #[test]
    fn match_precedence_matches_the_inventory_dataset() {
        let fields = [RecordField::new("name", "Database Admins")];
        let whole = record_matches(&fields, "database admins", &terms(&["database", "admins"]));
        assert_eq!(whole[0].match_kind, SearchMatchKind::WholeField);

        let token = record_matches(&fields, "admins", &terms(&["admins"]));
        assert_eq!(token[0].match_kind, SearchMatchKind::ExactToken);

        let prefix = record_matches(&fields, "data", &terms(&["data"]));
        assert_eq!(prefix[0].match_kind, SearchMatchKind::Prefix);

        let substring = record_matches(&fields, "base", &terms(&["base"]));
        assert_eq!(substring[0].match_kind, SearchMatchKind::Substring);
    }

    #[test]
    fn empty_terms_never_match_a_record() {
        let fields = [RecordField::new("name", "Database Admins")];
        assert!(record_matches(&fields, "", &[]).is_empty());
    }

    #[test]
    fn label_rank_uses_the_whole_query_precedence() {
        assert_eq!(label_rank("Database Admins", "database admins"), 0);
        assert_eq!(label_rank("Database Admins", "admins"), 1);
        assert_eq!(label_rank("Database Admins", "data"), 2);
        assert_eq!(label_rank("Database Admins", "base"), 3);
        assert_eq!(label_rank("Database Admins", "missing"), 4);
    }

    #[test]
    fn merge_keeps_totals_and_pages_the_ranked_union() {
        let sources = vec![
            RecordSourcePage {
                items: vec![record("access.group", "1", "Ops")],
                total: 7,
            },
            RecordSourcePage {
                items: vec![record("access.user", "2", "Ops Admin")],
                total: 3,
            },
        ];
        let (page, total) = merge_record_page(sources, "ops", 1, 1);
        assert_eq!(total, 10);
        assert_eq!(page.len(), 1);
        assert_eq!(label_of(&page[0]), "Ops Admin");
    }

    #[test]
    fn merge_orders_an_exact_label_before_a_token_match() {
        let sources = vec![RecordSourcePage {
            items: vec![
                record("access.user", "1", "Platform Team"),
                record("access.user", "2", "Platform"),
            ],
            total: 2,
        }];
        let (page, _) = merge_record_page(sources, "platform", 10, 0);
        assert_eq!(label_of(&page[0]), "Platform");
    }

    fn label_of(result: &SearchResult) -> String {
        match &result.identity {
            SearchIdentity::Record { label, .. } => label.clone(),
            SearchIdentity::Inventory { object, .. } => object.label.clone().unwrap_or_default(),
        }
    }
}
