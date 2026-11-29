//! Canonical portal-wide search contract: typed identities, semantic
//! destinations, category statuses and the grouped response envelope.

pub mod categories;
pub mod query;
pub mod record;
pub mod result;

pub use categories::{CATEGORY_READ_SCOPES, CategoryReadScopes, category_read_scopes};
pub use query::{SearchQuery, ValidatedSearchQuery};
pub use record::{
    RecordField, RecordSourcePage, label_rank, merge_record_page, push_label_rank_order_by,
    record_matches, record_result,
};
pub use result::{
    SearchCategory, SearchCategoryResult, SearchCategoryStatus, SearchDestination,
    SearchDestinationKind, SearchIdentity, SearchMatch, SearchResponse, SearchResult,
};
