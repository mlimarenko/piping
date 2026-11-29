//! The one provider registration list of portal search.
//!
//! Each provider owns its own file in the domain whose data it reads. Adding or
//! removing a provider touches this list only; the contract, the route and the
//! orchestration stay unchanged.
//!
//! Order is the envelope order of [`SearchCategory`]: inventory first, then the
//! record domains. The orchestration assembles results in this order regardless
//! of completion order, so the client sees a stable category sequence.

use crate::app::AppState;
use piping_inventory_domain::search::application::SearchProvider;
use piping_inventory_domain::search::domain::SearchCategory;
use piping_inventory_domain::shared::request_context::RequestContext;

mod access;
mod automation;
mod integrations;
mod inventory;
mod monitoring;

/// Providers for one request, in envelope order. Providers hold the request
/// state they need, so the application orchestration stays free of `AppState`.
pub(super) fn registered<'a>(
    state: &'a AppState,
    request_context: &'a RequestContext,
) -> Vec<Box<dyn SearchProvider + 'a>> {
    let mut providers: Vec<Box<dyn SearchProvider + 'a>> = vec![
        Box::new(inventory::InventorySearchProvider::new(
            state,
            request_context,
        )),
        Box::new(access::AccessSearchProvider::new(state, request_context)),
        Box::new(integrations::IntegrationsSearchProvider::new(
            state,
            request_context,
        )),
        Box::new(automation::AutomationSearchProvider::new(
            state,
            request_context,
        )),
        Box::new(monitoring::MonitoringSearchProvider::new(
            state,
            request_context,
        )),
    ];
    providers.sort_by_key(|provider| category_order(provider.category()));
    providers
}

/// Position of a category in the canonical envelope order.
fn category_order(category: SearchCategory) -> usize {
    SearchCategory::ALL
        .iter()
        .position(|candidate| *candidate == category)
        .unwrap_or(SearchCategory::ALL.len())
}
