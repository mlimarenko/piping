//! Canonical portal search route: `GET /api/v1/search`.

mod providers;

use axum::{Extension, Json, extract::State, http::HeaderMap, response::IntoResponse};

use crate::api::middleware::{auth::AuthContext, error::handle_app_error, request_id::RequestId};
use crate::api::rest::envelope_extractors::Query;
use crate::api::rest::request_context::build_request_context;
use crate::app::AppState;
use piping_inventory_domain::errors::AppError;
use piping_inventory_domain::search::application::search;
use piping_inventory_domain::search::domain::{SearchQuery, SearchResponse};

#[utoipa::path(get, path = "/api/v1/search", tag = "search", params(SearchQuery), responses(
    (status = 200, description = "Visible portal search results grouped by category", body = SearchResponse),
    (status = "4XX", description = "Invalid search or access denied", body = crate::api::rest::error_mapping::ApiErrorResponse),
    (status = "5XX", description = "Search failed", body = crate::api::rest::error_mapping::ApiErrorResponse),
))]
pub async fn search_query(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    auth_context: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    Query(query): Query<SearchQuery>,
) -> axum::response::Response {
    let context = build_request_context(&request_id, auth_context, &headers);
    let result = async {
        // Every provider reads per-domain permissions; anonymous callers get the
        // same 401 the retired inventory route returned.
        if context.user_id.is_none() {
            return Err(AppError::Auth("Authentication required".to_owned()));
        }
        let request = query.validate()?;
        let providers = providers::registered(&state, &context);
        search(&request, &providers).await
    }
    .await;
    match result {
        Ok(response) => Json(response).into_response(),
        Err(error) => handle_app_error(error),
    }
}
