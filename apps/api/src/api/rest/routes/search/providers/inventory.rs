//! Inventory adapter of the portal search provider port.
//!
//! It owns no ranking, count or permission logic: it calls the inventory search
//! execution entry, which compiles the caller's visibility predicates and runs
//! the existing SQL dataset. Results keep their inventory object, row path,
//! connection-target metadata and match details; the destination names the
//! inventory content-type token so the frontend resource route builder owns the
//! URL.

use async_trait::async_trait;

use crate::api::rest::routes::inventory::search as inventory_search;
use crate::app::AppState;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::inventory::domain::search::InventorySearchHit;
use piping_inventory_domain::search::application::{SearchProvider, SearchProviderPage};
use piping_inventory_domain::search::domain::{
    SearchCategory, SearchDestination, SearchIdentity, SearchResult, ValidatedSearchQuery,
};
use piping_inventory_domain::shared::request_context::RequestContext;

pub(super) struct InventorySearchProvider<'a> {
    state: &'a AppState,
    request_context: &'a RequestContext,
    /// Compiled once for this request: `is_available` and `search` share it, so
    /// the caller's policies are resolved a single time.
    scope: tokio::sync::OnceCell<inventory_search::InventorySearchScope>,
}

impl<'a> InventorySearchProvider<'a> {
    pub(super) fn new(state: &'a AppState, request_context: &'a RequestContext) -> Self {
        Self {
            state,
            request_context,
            scope: tokio::sync::OnceCell::new(),
        }
    }

    async fn scope(&self) -> Result<&inventory_search::InventorySearchScope, AppError> {
        self.scope
            .get_or_try_init(|| async {
                inventory_search::resolve_search_scope(self.state, self.request_context).await
            })
            .await
    }
}

#[async_trait]
impl SearchProvider for InventorySearchProvider<'_> {
    fn category(&self) -> SearchCategory {
        SearchCategory::Inventory
    }

    async fn is_available(&self) -> Result<bool, AppError> {
        // Availability is the compiled row scope, not a coarse collection gate:
        // a row-scoped inventory grant makes the category available, and a caller
        // with no readable inventory record drops the category instead of seeing
        // an empty authorized group.
        Ok(self.scope().await?.available())
    }

    async fn search(&self, request: &ValidatedSearchQuery) -> Result<SearchProviderPage, AppError> {
        let response =
            inventory_search::execute(self.state, self.scope().await?, &request.inventory).await?;
        Ok(SearchProviderPage {
            total: response.total,
            items: response.items.into_iter().map(inventory_result).collect(),
        })
    }
}

fn inventory_result(hit: InventorySearchHit) -> SearchResult {
    SearchResult {
        category: SearchCategory::Inventory,
        destination: SearchDestination::inventory_resource(hit.object.object_type.clone()),
        identity: SearchIdentity::Inventory {
            object: hit.object,
            path: hit.path,
            connection_target_id: hit.connection_target_id,
        },
        matches: hit.matches,
    }
}
