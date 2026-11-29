//! Provider port of portal search.
//!
//! Each domain implements this trait in its own file and is registered once in
//! the REST composition root. Authorization is checked before any query, count
//! or limit work: returning `Ok(false)` omits the category, while errors
//! propagate as the caller's own rejection.

use async_trait::async_trait;

use crate::errors::AppError;
use crate::search::domain::query::ValidatedSearchQuery;
use crate::search::domain::result::{SearchCategory, SearchResult};

/// One provider page. `total` is the provider's count after its permission
/// filter, not a client-side sum.
#[derive(Debug, Clone)]
pub struct SearchProviderPage {
    pub items: Vec<SearchResult>,
    pub total: i64,
}

#[async_trait]
pub trait SearchProvider: Send + Sync {
    fn category(&self) -> SearchCategory;

    /// Capability/token gate, evaluated before the provider queries, limits or
    /// counts. `Ok(false)` means the caller may not read this category, so the
    /// category is omitted from the envelope.
    async fn is_available(&self) -> Result<bool, AppError>;

    /// Runs the provider's own bounded query. The provider owns ranking,
    /// permission-safe fields and its total.
    async fn search(&self, request: &ValidatedSearchQuery) -> Result<SearchProviderPage, AppError>;
}
