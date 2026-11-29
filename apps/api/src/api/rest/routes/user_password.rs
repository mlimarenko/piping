//! REST handlers for the current user's local authentication password.

use axum::{
    Extension, Json,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use axum_extra::extract::CookieJar;
use serde::{Deserialize, Serialize};

use crate::api::middleware::error::handle_app_error;
use crate::api::middleware::request_id::RequestId;
use crate::api::rest::envelope_extractors::{EnvelopeJson, RequireAccountSession};
use crate::api::rest::request_context::build_request_context;
use crate::api::rest::routes::auth::{
    begin_login_attempt, build_session_removal_cookie, release_login_attempt,
};
use crate::app::AppState;
use piping_inventory_domain::access_control::application::validate_local_password;
use piping_inventory_domain::access_control::infrastructure::persistence::UserRepository;
use piping_inventory_domain::errors::AppError;

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ChangeOwnPasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ChangeOwnPasswordResponse {
    pub user_id: String,
    pub password_changed_at: String,
}

/// Change the current user's local password.
///
/// A successful change stores the new hash and retires every session of the
/// account in one transaction, including the session that made this request:
/// a session opened under the previous password must not survive it. The
/// response therefore also clears the session cookie, so the caller returns to
/// the sign-in screen instead of presenting a revoked session.
///
/// Only an interactive browser session may call this. Current-password
/// verification is a guessable operation, so every attempt is counted by the
/// same account/client/global limiter that bounds sign-in, before the password
/// hash is touched; a Redis failure refuses the change rather than skipping the
/// bound.
#[utoipa::path(
    put,
    path = "/api/v1/user/settings/password",
    tag = "user-settings",
    request_body = ChangeOwnPasswordRequest,
    responses(
        (status = 200, description = "Password changed; every session of the account is revoked", body = ChangeOwnPasswordResponse),
        (status = 400, description = "Invalid password request", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 401, description = "Authentication required or current password is invalid", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 403, description = "Interactive account session required; personal API tokens cannot change a password", body = crate::api::rest::error_mapping::ApiErrorResponse),
        (status = 429, description = "Too many current-password attempts", body = crate::api::rest::error_mapping::ApiErrorResponse),
    ),
)]
pub async fn change_own_password(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    RequireAccountSession(auth_context): RequireAccountSession,
    jar: CookieJar,
    headers: HeaderMap,
    EnvelopeJson(payload): EnvelopeJson<ChangeOwnPasswordRequest>,
) -> Response {
    let request_context = build_request_context(&request_id, Some(auth_context), &headers);
    let user_id = match request_context.require_authenticated_user_id() {
        Ok(value) => value,
        Err(error) => return handle_app_error(error),
    };

    // The account bucket is keyed by the persisted username, never by a value
    // from the request body, so a password-change guess draws on the same bound
    // as a sign-in guess against this account.
    let username = match state.repositories.users.get_by_id(user_id).await {
        Ok(Some(user)) => user.username,
        Ok(None) => {
            return handle_app_error(AppError::Auth("Authentication required".to_string()));
        }
        Err(error) => return handle_app_error(error),
    };
    let attempt = match begin_login_attempt(&state, &headers, &username).await {
        Ok(attempt) => attempt,
        Err(response) => return response,
    };

    let auth_service = state.services.auth.clone();
    let proof = match auth_service
        .verify_local_password_for_user(user_id, &payload.current_password)
        .await
    {
        Ok(proof) => proof,
        // A refused verification stays counted; only a match releases the slots.
        Err(error) => return handle_app_error(error),
    };
    release_login_attempt(&state, &attempt).await;

    if let Err(error) = validate_local_password(
        payload.new_password.trim(),
        state.settings.auth.password_min_length,
    ) {
        return handle_app_error(error);
    }

    // The change carries the receipt of the credential that just verified, so a
    // reset committed in between wins and this attempt changes nothing.
    let service = state.services.access_control_admin.clone();
    match service
        .change_own_password(user_id, &payload.new_password, &proof)
        .await
    {
        Ok(result) => (
            jar.add(build_session_removal_cookie(&state)),
            Json(ChangeOwnPasswordResponse {
                user_id: result.user_id.to_string(),
                password_changed_at: result.password_changed_at.to_rfc3339(),
            }),
        )
            .into_response(),
        Err(error) => handle_app_error(error),
    }
}
