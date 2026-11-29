use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};
use tracing::{error, info};

use piping_inventory_domain::errors::AppError;

use crate::api::rest::error_mapping::map_app_error_to_http;

/// Middleware to map AppError into HTTP responses
pub async fn error_middleware(request: Request, next: Next) -> Response {
    // If response has an error status, try to extract AppError from extensions
    // Response mapping stays explicit in handlers and the shared error handler layer.
    next.run(request).await
}

/// Convert AppError to HTTP response
pub fn handle_app_error(error: AppError) -> Response {
    let error_display = error.to_string();
    let response = map_app_error_to_http(error);
    log_app_error(response.status(), &error_display);
    response
}

/// Log one failed request at the level its status implies.
///
/// Shared with the single-flight discovery cache: every request answered from
/// one failed render logs its own line.
pub(crate) fn log_app_error(status: StatusCode, error_display: &str) {
    if status.is_server_error() {
        log_server_app_error(status, error_display);
    } else {
        log_client_app_error(status, error_display);
    }
}

fn log_server_app_error(status: StatusCode, error_display: &str) {
    error!(
        target: "piping_backend::api::errors",
        %status,
        error = %error_display,
        "request handler returned AppError",
    );
}

fn log_client_app_error(status: StatusCode, error_display: &str) {
    info!(
        target: "piping_backend::api::errors",
        %status,
        error = %error_display,
        "request handler returned AppError",
    );
}
