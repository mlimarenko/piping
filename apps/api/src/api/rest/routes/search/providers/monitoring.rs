//! Monitoring adapter of the portal search provider port.
//!
//! The category is gated by the same `Read × MONITORING` capability the
//! monitoring configuration routes use, so a caller without it loses the whole
//! category instead of receiving an empty one, and a failed gate never widens
//! visibility.
//!
//! Each source contributes one ranked page of human identities and the source's
//! own count; the shared record merge owns the ranking, deduplication and the
//! category page. Identity is the record's name (plus the profile slug and the
//! metric-query display label, which is what the operator reads on those two
//! surfaces). `query_url`, credential bindings, `options` payloads and raw query
//! text are never selected, matched or quoted, so no result can carry one.
//!
//! Sources: `monitoring_profile`, `monitoring_query_source`,
//! `monitoring_alert_source`, `monitoring_metric_set`, `monitoring_metric_query`,
//! `monitoring_exporter`, `monitoring_target_rule` and the built-in preset
//! catalogue.
//!
//! A target rule has no name column, so its identity is composed from the
//! generated `Rule <id prefix>` label and the names of the profiles it targets —
//! what every rule surface already shows. Its `match` predicate document is never
//! selected, matched or quoted. The static presets are projected through their
//! owner's own catalogue by stable `exporter_slug` plus published name and
//! description; no query body is read.

use async_trait::async_trait;

use crate::api::access_control_helpers::build_policy_evaluation_service;
use crate::api::rest::routes::monitoring::preset_identities;
use crate::app::AppState;
use piping_monitoring::infrastructure::persistence::{
    MonitoringSearchPage, MonitoringSearchRecord, search_alert_sources, search_exporters,
    search_metric_queries, search_metric_sets, search_profiles, search_query_sources,
    search_target_rules,
};
use piping_inventory_domain::access_control::domain::{Action, ResourceType};
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::search::SearchTerm;
use piping_inventory_domain::search::application::{SearchProvider, SearchProviderPage};
use piping_inventory_domain::search::domain::{
    RecordField, RecordSourcePage, SearchCategory, SearchDestination, SearchResult,
    ValidatedSearchQuery, label_rank, merge_record_page, record_matches, record_result,
};
use piping_inventory_domain::shared::request_context::RequestContext;

const PROFILE_RECORD_TYPE: &str = "monitoring.profile";
const QUERY_SOURCE_RECORD_TYPE: &str = "monitoring.query_source";
const ALERT_SOURCE_RECORD_TYPE: &str = "monitoring.alert_source";
const METRIC_SET_RECORD_TYPE: &str = "monitoring.metric_set";
const METRIC_QUERY_RECORD_TYPE: &str = "monitoring.metric_query";
const EXPORTER_RECORD_TYPE: &str = "monitoring.exporter";
const TARGET_RULE_RECORD_TYPE: &str = "monitoring.target_rule";
const PRESET_RECORD_TYPE: &str = "monitoring.exporter_preset";

/// Semantic destinations of the monitoring records. The frontend route builders
/// own the URLs; `focus` is the record label the destination list may seed.
const PROFILE_SECTION: &str = "monitoring.profiles";
const QUERY_SOURCE_SECTION: &str = "monitoring.query-sources";
const ALERT_SOURCE_SECTION: &str = "monitoring.alert-sources";
const METRIC_SET_SECTION: &str = "monitoring.metric-sets";
const METRIC_QUERY_SECTION: &str = "monitoring.queries";
const EXPORTER_SECTION: &str = "monitoring.exporters";
const TARGET_RULE_SECTION: &str = "monitoring.target-rules";
const PRESET_SECTION: &str = "monitoring.presets";

pub(super) struct MonitoringSearchProvider<'a> {
    state: &'a AppState,
    request_context: &'a RequestContext,
}

impl<'a> MonitoringSearchProvider<'a> {
    pub(super) fn new(state: &'a AppState, request_context: &'a RequestContext) -> Self {
        Self {
            state,
            request_context,
        }
    }
}

#[async_trait]
impl SearchProvider for MonitoringSearchProvider<'_> {
    fn category(&self) -> SearchCategory {
        SearchCategory::Monitoring
    }

    async fn is_available(&self) -> Result<bool, AppError> {
        // The monitoring REST surfaces gate their reads with exactly this
        // capability and no resource id; a per-record scope does not exist, so
        // the category is readable as a whole or not at all.
        match build_policy_evaluation_service(self.state)
            .ensure_access(
                self.request_context,
                Action::Read,
                ResourceType::Monitoring,
                None,
            )
            .await
        {
            Ok(()) => Ok(true),
            // A denied caller omits the category. Reporting `Forbidden` here
            // would reject the whole portal search for one unreadable domain.
            Err(AppError::Forbidden(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn search(&self, request: &ValidatedSearchQuery) -> Result<SearchProviderPage, AppError> {
        // A blank query is answered with no rows, never with a listing of the
        // monitoring tables.
        if !request.has_terms() {
            return Ok(SearchProviderPage {
                items: Vec::new(),
                total: 0,
            });
        }
        let whole_query = request.query_text();
        let terms = request
            .terms()
            .iter()
            .map(|term| term.text().to_lowercase())
            .collect::<Vec<_>>();
        // Each source selects its first `offset + limit` ranked rows, so the
        // merge cannot lose a better-ranked row to a per-source page bound. One
        // row is still read when the caller asks for an empty page, because that
        // row carries the source's own total.
        let window = i64::from(request.offset())
            .saturating_add(i64::from(request.limit()))
            .max(1);
        let pool = &self.state.db_pool;

        let sources = vec![
            record_source(
                search_profiles(pool, whole_query, &terms, window).await?,
                PROFILE_RECORD_TYPE,
                PROFILE_SECTION,
                request,
            ),
            record_source(
                search_query_sources(pool, whole_query, &terms, window).await?,
                QUERY_SOURCE_RECORD_TYPE,
                QUERY_SOURCE_SECTION,
                request,
            ),
            record_source(
                search_alert_sources(pool, whole_query, &terms, window).await?,
                ALERT_SOURCE_RECORD_TYPE,
                ALERT_SOURCE_SECTION,
                request,
            ),
            record_source(
                search_metric_sets(pool, whole_query, &terms, window).await?,
                METRIC_SET_RECORD_TYPE,
                METRIC_SET_SECTION,
                request,
            ),
            record_source(
                search_metric_queries(pool, whole_query, &terms, window).await?,
                METRIC_QUERY_RECORD_TYPE,
                METRIC_QUERY_SECTION,
                request,
            ),
            record_source(
                search_exporters(pool, whole_query, &terms, window).await?,
                EXPORTER_RECORD_TYPE,
                EXPORTER_SECTION,
                request,
            ),
            record_source(
                search_target_rules(pool, whole_query, &terms, window).await?,
                TARGET_RULE_RECORD_TYPE,
                TARGET_RULE_SECTION,
                request,
            ),
            preset_source(request, window),
        ];

        let (items, total) =
            merge_record_page(sources, whole_query, request.limit(), request.offset());
        Ok(SearchProviderPage { items, total })
    }
}

/// The built-in preset catalogue as a record source.
///
/// The catalogue is static, so it is filtered, ranked and counted in memory from
/// the owner's own projection: the stable `exporter_slug` an operator can address,
/// the published name and the description. No query, threshold or option document
/// is read.
fn preset_source(request: &ValidatedSearchQuery, window: i64) -> RecordSourcePage {
    let mut hits = preset_identities()
        .filter_map(|preset| {
            let fields = [
                RecordField::labelled("key", "", "Key", preset.key),
                RecordField::labelled("name", "", "Name", preset.name),
                RecordField::labelled("description", "", "Description", preset.description),
            ];
            let matches = record_matches(&fields, request.query_text(), request.terms());
            if matches.is_empty() {
                return None;
            }
            Some(record_result(
                SearchCategory::Monitoring,
                PRESET_RECORD_TYPE,
                preset.key,
                preset.name,
                SearchDestination::page(PRESET_SECTION, Some(preset.name.to_owned())),
                matches,
            ))
        })
        .collect::<Vec<SearchResult>>();
    let total = i64::try_from(hits.len()).unwrap_or(i64::MAX);
    hits.sort_by(|left, right| {
        let left_label = record_label(left);
        let right_label = record_label(right);
        label_rank(&left_label, request.query_text())
            .cmp(&label_rank(&right_label, request.query_text()))
            .then_with(|| left_label.cmp(&right_label))
    });
    hits.truncate(usize::try_from(window).unwrap_or(usize::MAX));
    RecordSourcePage { items: hits, total }
}

fn record_label(result: &SearchResult) -> String {
    match &result.identity {
        piping_inventory_domain::search::domain::SearchIdentity::Record { label, .. } => {
            label.clone()
        }
        piping_inventory_domain::search::domain::SearchIdentity::Inventory { .. } => String::new(),
    }
}

fn record_source(
    page: MonitoringSearchPage,
    record_type: &'static str,
    section: &'static str,
    request: &ValidatedSearchQuery,
) -> RecordSourcePage {
    RecordSourcePage {
        items: page
            .records
            .into_iter()
            .map(|record| record_hit(record, record_type, section, request))
            .collect(),
        total: page.total,
    }
}

/// One hit of a row the repository already accepted as a member.
///
/// Membership belongs to the SQL identity query, and its count is the source
/// total; this function only *describes* the match. When the shared classifier
/// cannot attribute the query to one of the exposed fields — for example a term
/// that matched a composed identity expression rather than a single column — the
/// row is still a hit with no snippet, never dropped. Dropping it would leave a
/// source whose `total` exceeds its items and make the page bound skip records.
fn record_hit(
    record: MonitoringSearchRecord,
    record_type: &'static str,
    section: &'static str,
    request: &ValidatedSearchQuery,
) -> SearchResult {
    describe(
        record,
        record_type,
        section,
        request.query_text(),
        request.terms(),
    )
}

fn describe(
    record: MonitoringSearchRecord,
    record_type: &'static str,
    section: &'static str,
    whole_query: &str,
    terms: &[SearchTerm],
) -> SearchResult {
    let fields = record
        .fields
        .iter()
        .map(|field| RecordField {
            field: field.field,
            label_key: field.label_key,
            label: None,
            value: field.value.as_str(),
        })
        .collect::<Vec<RecordField<'_>>>();
    let matches = record_matches(&fields, whole_query, terms);
    record_result(
        SearchCategory::Monitoring,
        record_type,
        record.id.to_string(),
        record.label.clone(),
        SearchDestination::section(section, Some(record.label)),
        matches,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use piping_monitoring::infrastructure::persistence::MonitoringSearchField;
    use uuid::Uuid;

    /// A row the SQL identity query accepted stays a hit even when the shared
    /// classifier cannot attribute the query to one exposed field — the case a
    /// composed identity (label built from an id and a related name) produces.
    /// The count and the items must stay consistent, so this must not be
    /// filtered out.
    #[test]
    fn a_member_row_without_an_attributable_field_is_still_a_hit() {
        let record = MonitoringSearchRecord {
            id: Uuid::now_v7(),
            label: "Rule 1a2b3c4d · Profile Linux".to_owned(),
            fields: vec![MonitoringSearchField {
                field: "profiles",
                label_key: "",
                value: "Profile Linux".to_owned(),
            }],
        };
        let terms = [SearchTerm::Text("rule".to_owned())];
        let hit = describe(
            record.clone(),
            "monitoring.target_rule",
            "monitoring.target-rules",
            "rule",
            &terms,
        );
        assert!(hit.matches.is_empty(), "no exposed field carries the term");
        match hit.identity {
            piping_inventory_domain::search::domain::SearchIdentity::Record { label, .. } => {
                assert_eq!(label, record.label);
            }
            piping_inventory_domain::search::domain::SearchIdentity::Inventory { .. } => {
                panic!("a monitoring record must keep its record identity")
            }
        }
    }

    /// The classifier still quotes the field that does carry a term.
    #[test]
    fn a_member_row_quotes_the_field_that_matched() {
        let record = MonitoringSearchRecord {
            id: Uuid::now_v7(),
            label: "Linux fleet".to_owned(),
            fields: vec![MonitoringSearchField {
                field: "name",
                label_key: "",
                value: "Linux fleet".to_owned(),
            }],
        };
        let terms = [SearchTerm::Text("linux".to_owned())];
        let hit = describe(
            record,
            "monitoring.profile",
            "monitoring.profiles",
            "linux",
            &terms,
        );
        assert_eq!(hit.matches.len(), 1);
        assert_eq!(hit.matches[0].field, "name");
    }
}
