//! PIP-664: the session response separates any-object capability hints from
//! exact entry decisions for non-filtered surfaces.
//!
//! `capabilities` keeps its established meaning: a grant on *some* object of a
//! type surfaces there, so the SPA can offer row-scoped controls. `ui_capabilities`
//! must answer a stricter question — would this request pass the owning route's
//! collection/global guard? A scoped `Read` on `USER` is therefore enough for
//! `capabilities` and not enough for the user-list entry, a scoped `ViewAudit`
//! never opens the global audit log, and the `settings`/`branding` identities
//! match only their exact resource id.
//!
//! The suite drives the real router and real policy engine against an isolated
//! database; it never substitutes a fake policy interpreter.
//!
//! The playbook setup entries follow the same rule: each playbook list route
//! guards its whole collection with a bare `Read`, so a session reports the
//! entry only when that collection guard would pass.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{login_and_get_cookie, request, request_with_auth, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Credential for the throwaway accounts this suite drives.
const LIMITED_PASSWORD: &str = "ui-capabilities-123456";

const ME: &str = "/api/v1/auth/me";
const USERS: &str = "/api/v1/admin/access-control/users";
const ROLES: &str = "/api/v1/admin/access-control/roles";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const ASSIGNMENTS: &str = "/api/v1/admin/access-control/role-assignments";
const API_TOKENS: &str = "/api/v1/user/settings/api-tokens";
const SCOPE_CATALOG: &str = "/api/v1/user/settings/api-tokens/scope-catalog";
const WEBHOOKS: &str = "/api/v1/webhooks";
const OIDC_SETTINGS: &str = "/api/v1/admin/auth/oidc/settings";

/// One caller: the application router plus the session cookie to send.
struct Api<'a> {
    app: &'a axum::Router,
    cookie: String,
}

impl<'a> Api<'a> {
    fn new(app: &'a axum::Router, cookie: &str) -> Self {
        Self {
            app,
            cookie: cookie.to_string(),
        }
    }

    async fn call(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> TestResult<(StatusCode, Value)> {
        let body = body.map(|value| value.to_string());
        let (status, bytes) = request(
            self.app,
            method,
            uri,
            body.as_deref(),
            Some(self.cookie.as_str()),
        )
        .await?;
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Ok((status, value))
    }

    async fn ok(&self, method: &str, uri: &str, body: Option<Value>) -> TestResult<Value> {
        let (status, value) = self.call(method, uri, body).await?;
        assert_eq!(status, StatusCode::OK, "{method} {uri} answered {value}");
        Ok(value)
    }
}

fn local_user(username: &str) -> Value {
    json!({
        "username": username,
        "email": format!("{username}@test.local"),
        "status": "active",
        "auth_source": "local",
        "external_id": null,
    })
}

fn user_with_credential(username: &str) -> Value {
    let mut body = local_user(username);
    body["credential"] = json!({"mode": "manual", "password": LIMITED_PASSWORD});
    body
}

async fn post_login(app: &axum::Router, username: &str) -> TestResult<(String, Value)> {
    let body = json!({
        "identifier": username,
        "password": LIMITED_PASSWORD,
    })
    .to_string();
    let (status, bytes) = request(app, "POST", "/api/v1/auth/login", Some(&body), None).await?;
    assert_eq!(status, StatusCode::OK, "login as {username}");
    let value: Value = serde_json::from_slice(&bytes)?;
    let cookie = login_and_get_cookie(app, username, LIMITED_PASSWORD)
        .await
        .ok_or_else(|| format!("session cookie for {username}"))?;
    Ok((cookie, value))
}

async fn seed_user(admin: &Api<'_>, username: &str) -> TestResult<String> {
    let created = admin
        .ok("POST", USERS, Some(user_with_credential(username)))
        .await?;
    created["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "created user id".into())
}

async fn seed_role(admin: &Api<'_>, label: &str) -> TestResult<String> {
    let created = admin
        .ok(
            "POST",
            ROLES,
            Some(json!({"name": format!("{label}-{}", unique_suffix()), "description": null})),
        )
        .await?;
    created["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "created role id".into())
}

async fn seed_named_role(admin: &Api<'_>, name: &str) -> TestResult<String> {
    let created = admin
        .ok(
            "POST",
            ROLES,
            Some(json!({"name": name, "description": null})),
        )
        .await?;
    created["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "created role id".into())
}

async fn seed_policy_with_effect(
    admin: &Api<'_>,
    label: &str,
    effect: &str,
    actions: Value,
    resource_types: Value,
    resources: Value,
    subjects: Value,
) -> TestResult<String> {
    let created = admin
        .ok(
            "POST",
            POLICIES,
            Some(json!({
                "name": format!("{label}-{}", unique_suffix()),
                "description": null,
                "effect": effect,
                "actions": actions,
                "resource_types": resource_types,
                "constraints": null,
                "subjects": subjects,
                "resources": resources,
                "enabled": true,
            })),
        )
        .await?;
    created["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "created policy id".into())
}

async fn seed_policy(
    admin: &Api<'_>,
    label: &str,
    actions: Value,
    resource_types: Value,
    resources: Value,
    subjects: Value,
) -> TestResult<String> {
    seed_policy_with_effect(
        admin,
        label,
        "allow",
        actions,
        resource_types,
        resources,
        subjects,
    )
    .await
}

async fn assign_role(admin: &Api<'_>, user_id: &str, role_id: &str) -> TestResult<String> {
    let created = admin
        .ok(
            "POST",
            ASSIGNMENTS,
            Some(json!({"user_id": user_id, "group_id": null, "role_id": role_id})),
        )
        .await?;
    created["id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "created assignment id".into())
}

/// Create an account and bind one role carrying exactly one policy.
async fn seed_principal(
    admin: &Api<'_>,
    label: &str,
    actions: Value,
    resource_types: Value,
    resources: Value,
) -> TestResult<(String, String)> {
    let username = format!("{label}-{}", unique_suffix());
    let user_id = seed_user(admin, &username).await?;
    let role_id = seed_role(admin, label).await?;
    seed_policy(
        admin,
        label,
        actions,
        resource_types,
        resources,
        json!([format!("role:{role_id}")]),
    )
    .await?;
    assign_role(admin, &user_id, &role_id).await?;
    Ok((username, user_id))
}

fn has(capabilities: &Value, field: &str, action: &str, resource_type: &str) -> bool {
    capabilities
        .get(field)
        .and_then(Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| {
                entry.get("action").and_then(Value::as_str) == Some(action)
                    && entry.get("resource_type").and_then(Value::as_str) == Some(resource_type)
            })
        })
}

fn entries(capabilities: &Value, field: &str) -> usize {
    capabilities
        .get(field)
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

async fn session_body(api: &Api<'_>) -> TestResult<Value> {
    api.ok("GET", ME, None).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn native_catalog_entry_tracks_collection_read() -> TestResult {
    let harness = isolated_app::harness("native_catalog_read", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());
    let username = format!("native-catalog-reader-{}", unique_suffix());
    let user_id = seed_user(&admin, &username).await?;
    let role_id = seed_role(&admin, "native-catalog-reader").await?;
    let subject = json!([format!("role:{role_id}")]);
    let global_read = seed_policy(
        &admin,
        "native-catalog-global",
        json!(["READ"]),
        json!(["INVENTORY"]),
        json!(["*"]),
        subject.clone(),
    )
    .await?;
    seed_policy(
        &admin,
        "native-catalog-object",
        json!(["READ"]),
        json!(["INVENTORY"]),
        json!([format!("inventory:{}", Uuid::now_v7())]),
        subject,
    )
    .await?;
    assign_role(&admin, &user_id, &role_id).await?;
    let (cookie, login) = post_login(&harness.app, &username).await?;
    let editor = Api::new(&harness.app, &cookie);
    let uri = "/api/v1/sync/targets/local-inventory/resources";

    assert!(has(&login, "ui_capabilities", "READ", "INVENTORY"));
    let before = session_body(&editor).await?;
    assert!(has(&before, "ui_capabilities", "READ", "INVENTORY"));
    assert_eq!(editor.call("GET", uri, None).await?.0, StatusCode::OK);

    admin
        .ok("DELETE", &format!("{POLICIES}/{global_read}"), None)
        .await?;
    let after = session_body(&editor).await?;
    assert_eq!(after["roles"], before["roles"]);
    assert!(has(&after, "capabilities", "READ", "INVENTORY"));
    assert!(!has(&after, "ui_capabilities", "READ", "INVENTORY"));
    assert_eq!(
        editor.call("GET", uri, None).await?.0,
        StatusCode::FORBIDDEN
    );

    isolated_app::shutdown(harness).await
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn ui_capabilities_report_exact_entry_decisions() -> TestResult {
    let harness = isolated_app::harness("pip664_ui_capabilities", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());

    // No grant at all: neither the any-object grid nor the entry grid has rows.
    let no_grant_name = format!("pip664-none-{}", unique_suffix());
    let no_grant_id = seed_user(&admin, &no_grant_name).await?;
    let (no_grant_cookie, _) = post_login(&harness.app, &no_grant_name).await?;
    let no_grant = Api::new(&harness.app, &no_grant_cookie);
    let body = session_body(&no_grant).await?;
    assert_eq!(body["user_id"], json!(no_grant_id));
    assert_eq!(entries(&body, "capabilities"), 0, "no grants: {body}");
    assert_eq!(entries(&body, "ui_capabilities"), 0, "no grants: {body}");

    // A row-scoped `Read × USER` grant is an any-object capability, not a
    // collection-read entry.
    let (scoped_user_name, _) = seed_principal(
        &admin,
        "pip664-scoped-user",
        json!(["READ"]),
        json!(["USER"]),
        json!([format!("user:{no_grant_id}")]),
    )
    .await?;
    let (scoped_user_cookie, _) = post_login(&harness.app, &scoped_user_name).await?;
    let scoped_user = Api::new(&harness.app, &scoped_user_cookie);
    let body = session_body(&scoped_user).await?;
    assert!(
        has(&body, "capabilities", "READ", "USER"),
        "scoped grant must stay an any-object capability: {body}"
    );
    assert!(
        !has(&body, "ui_capabilities", "READ", "USER"),
        "scoped grant must not open the user collection: {body}"
    );

    // A global `Read × USER` grant passes both.
    let (global_user_name, _) = seed_principal(
        &admin,
        "pip664-global-user",
        json!(["READ"]),
        json!(["USER"]),
        json!(["*"]),
    )
    .await?;
    let (global_user_cookie, global_user_login) =
        post_login(&harness.app, &global_user_name).await?;
    assert!(
        has(&global_user_login, "ui_capabilities", "READ", "USER"),
        "login response must carry the same entry decision: {global_user_login}"
    );
    let global_user = Api::new(&harness.app, &global_user_cookie);
    let body = session_body(&global_user).await?;
    assert!(has(&body, "capabilities", "READ", "USER"), "{body}");
    assert!(has(&body, "ui_capabilities", "READ", "USER"), "{body}");

    // The Keycloak settings entry matches the canonical `settings` identity and
    // not a sibling probe identity.
    let (keycloak_name, _) = seed_principal(
        &admin,
        "pip664-keycloak-settings",
        json!(["READ"]),
        json!(["KEYCLOAK"]),
        json!(["settings"]),
    )
    .await?;
    let (keycloak_cookie, _) = post_login(&harness.app, &keycloak_name).await?;
    let keycloak = Api::new(&harness.app, &keycloak_cookie);
    let body = session_body(&keycloak).await?;
    assert!(
        has(&body, "ui_capabilities", "READ", "KEYCLOAK"),
        "exact settings id must open Keycloak settings: {body}"
    );

    let (wrong_keycloak_name, _) = seed_principal(
        &admin,
        "pip664-keycloak-other",
        json!(["READ"]),
        json!(["KEYCLOAK"]),
        json!(["test-connection"]),
    )
    .await?;
    let (wrong_keycloak_cookie, _) = post_login(&harness.app, &wrong_keycloak_name).await?;
    let wrong_keycloak = Api::new(&harness.app, &wrong_keycloak_cookie);
    let body = session_body(&wrong_keycloak).await?;
    assert!(
        !has(&body, "ui_capabilities", "READ", "KEYCLOAK"),
        "a sibling id must not open Keycloak settings: {body}"
    );

    // Audit: scoped `ViewAudit` stays an any-object capability; only the global
    // collection guard opens the log entry.
    let (scoped_audit_name, _) = seed_principal(
        &admin,
        "pip664-scoped-audit",
        json!(["VIEW_AUDIT"]),
        json!(["AUDIT_EVENT"]),
        json!([format!("audit_event:{}", Uuid::now_v7())]),
    )
    .await?;
    let (scoped_audit_cookie, _) = post_login(&harness.app, &scoped_audit_name).await?;
    let scoped_audit = Api::new(&harness.app, &scoped_audit_cookie);
    let body = session_body(&scoped_audit).await?;
    assert!(
        has(&body, "capabilities", "VIEW_AUDIT", "AUDIT_EVENT"),
        "scoped audit grant must stay a capability: {body}"
    );
    assert!(
        !has(&body, "ui_capabilities", "VIEW_AUDIT", "AUDIT_EVENT"),
        "scoped audit grant must not open the global log: {body}"
    );

    let (global_audit_name, _) = seed_principal(
        &admin,
        "pip664-global-audit",
        json!(["VIEW_AUDIT"]),
        json!(["AUDIT_EVENT"]),
        json!(["audit_event:*"]),
    )
    .await?;
    let (global_audit_cookie, _) = post_login(&harness.app, &global_audit_name).await?;
    let global_audit = Api::new(&harness.app, &global_audit_cookie);
    let body = session_body(&global_audit).await?;
    assert!(
        has(&body, "ui_capabilities", "VIEW_AUDIT", "AUDIT_EVENT"),
        "global audit grant must open the log entry: {body}"
    );

    // A privileged-looking role name carries no authority by itself.
    let privileged_name = format!("pip664-name-only-{}", unique_suffix());
    let privileged_id = seed_user(&admin, &privileged_name).await?;
    let privileged_role = seed_named_role(&admin, "administrator").await?;
    assign_role(&admin, &privileged_id, &privileged_role).await?;
    let (privileged_cookie, _) = post_login(&harness.app, &privileged_name).await?;
    let privileged = Api::new(&harness.app, &privileged_cookie);
    let body = session_body(&privileged).await?;
    assert_eq!(
        entries(&body, "ui_capabilities"),
        0,
        "role name alone must grant nothing: {body}"
    );

    // A bearer token cannot widen the session's entries. `/auth/me` answers the
    // cookie session; the admin PAT in the same request must not contribute its
    // broader `Read × USER` grant.
    let (status, token) = admin
        .call(
            "POST",
            API_TOKENS,
            Some(json!({
                "name": format!("pip664-admin-read-{}", unique_suffix()),
                "scopes": [{"action": "read", "resource_type": "user", "resource_pattern": "*"}],
            })),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "admin API token creation must succeed"
    );
    let token_value = token["token_value"]
        .as_str()
        .ok_or("created token value is missing")?
        .to_string();
    let (status, bytes) = request_with_auth(
        &harness.app,
        "GET",
        ME,
        None,
        Some(no_grant_cookie.as_str()),
        Some(token_value.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        body["user_id"],
        json!(no_grant_id),
        "cookie session wins: {body}"
    );
    assert_eq!(
        entries(&body, "ui_capabilities"),
        0,
        "a bearer token must not widen session entries: {body}"
    );

    // Bearer-only callers have no session, so the capability path is not
    // reachable without the cookie.
    let (status, _) = request_with_auth(
        &harness.app,
        "GET",
        ME,
        None,
        None,
        Some(token_value.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a bearer token must not authenticate /auth/me"
    );

    isolated_app::shutdown(harness).await
}

/// Seed a Keycloak principal that can act on the `settings` identity and,
/// optionally, on one additional Keycloak resource id.
async fn seed_keycloak_principal(
    admin: &Api<'_>,
    label: &str,
    settings_actions: Value,
    extra_resources: Option<Value>,
) -> TestResult<String> {
    let username = format!("{label}-{}", unique_suffix());
    let user_id = seed_user(admin, &username).await?;
    let role_id = seed_role(admin, label).await?;
    let subject = json!([format!("role:{role_id}")]);
    seed_policy(
        admin,
        label,
        settings_actions,
        json!(["KEYCLOAK"]),
        json!(["settings"]),
        subject.clone(),
    )
    .await?;
    if let Some(resources) = extra_resources {
        seed_policy(
            admin,
            label,
            json!(["READ"]),
            json!(["KEYCLOAK"]),
            resources,
            subject,
        )
        .await?;
    }
    assign_role(admin, &user_id, &role_id).await?;
    Ok(username)
}

/// `can_test_connection` is the exact live-probe decision, not the page-read
/// decision: the GET response returns config with `false` for settings-only
/// authority, `true` once the `test-connection` id is granted, and `false` for a
/// wrong id. The write response reports the same request-derived value.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn oidc_settings_expose_probe_affordance_from_request_authority() -> TestResult {
    let harness = isolated_app::harness("pip664_oidc_probe", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());

    // Reading the SSO page does not imply the separate live probe.
    let name =
        seed_keycloak_principal(&admin, "pip664-oidc-settings", json!(["READ"]), None).await?;
    let (cookie, _) = post_login(&harness.app, &name).await?;
    let page_reader = Api::new(&harness.app, &cookie);
    let body = page_reader.ok("GET", OIDC_SETTINGS, None).await?;
    assert_eq!(
        body["can_test_connection"],
        json!(false),
        "settings read alone must not expose the probe: {body}"
    );
    assert_eq!(
        body["provisioning_mode"],
        json!("manual"),
        "the config itself must still be returned: {body}"
    );

    // The exact probe identity turns the affordance on, and the write response
    // reports the same current-request decision rather than a default.
    let name = seed_keycloak_principal(
        &admin,
        "pip664-oidc-probe",
        json!(["READ", "UPDATE"]),
        Some(json!(["test-connection"])),
    )
    .await?;
    let (cookie, _) = post_login(&harness.app, &name).await?;
    let probe_reader = Api::new(&harness.app, &cookie);
    let body = probe_reader.ok("GET", OIDC_SETTINGS, None).await?;
    assert_eq!(
        body["can_test_connection"],
        json!(true),
        "exact test-connection read must expose the probe: {body}"
    );

    let update = json!({
        "enabled": false,
        "issuer_url": "https://idp.example.test/realms/pip664",
        "client_id": "pip664-ui",
        "client_secret_enabled": false,
        "client_secret_value": null,
        "redirect_url": "https://pip.example.test/api/v1/auth/sso/callback",
        "scopes": ["openid"],
        "group_claim": "groups",
        "provisioning_mode": "manual",
    });
    let body = probe_reader.ok("PUT", OIDC_SETTINGS, Some(update)).await?;
    assert_eq!(
        body["can_test_connection"],
        json!(true),
        "the write response must reflect request authority, not default false: {body}"
    );

    // A sibling id is not the probe identity.
    let name = seed_keycloak_principal(
        &admin,
        "pip664-oidc-wrong",
        json!(["READ"]),
        Some(json!(["test-connection-wrong"])),
    )
    .await?;
    let (cookie, _) = post_login(&harness.app, &name).await?;
    let wrong_id = Api::new(&harness.app, &cookie);
    let body = wrong_id.ok("GET", OIDC_SETTINGS, None).await?;
    assert_eq!(
        body["can_test_connection"],
        json!(false),
        "a wrong id must not imply probe authority: {body}"
    );

    isolated_app::shutdown(harness).await
}

/// Seed a principal whose single role carries several policies.
async fn seed_multi_policy_principal(
    admin: &Api<'_>,
    label: &str,
    grants: &[(Value, Value, Value)],
) -> TestResult<String> {
    let username = format!("{label}-{}", unique_suffix());
    let user_id = seed_user(admin, &username).await?;
    let role_id = seed_role(admin, label).await?;
    let subject = json!([format!("role:{role_id}")]);
    for (actions, resource_types, resources) in grants {
        seed_policy(
            admin,
            label,
            actions.clone(),
            resource_types.clone(),
            resources.clone(),
            subject.clone(),
        )
        .await?;
    }
    assign_role(admin, &user_id, &role_id).await?;
    Ok(username)
}

/// UI entries mirror the composite route guards: restore needs the full
/// backup-update + policy/role-management combination, proxy mutations need the
/// global secret guard, and a same-user bearer cannot narrow the session
/// metadata. No restore, proxy mutation or outbound call is performed.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn composite_entries_and_session_normalization() -> TestResult {
    let harness = isolated_app::harness("pip664_composite", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());

    // --- Backup restore composite ------------------------------------------
    let username = seed_multi_policy_principal(
        &admin,
        "pip664-backup-update",
        &[(json!(["READ", "UPDATE"]), json!(["BACKUP"]), json!(["*"]))],
    )
    .await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let api = Api::new(&harness.app, &cookie);
    let body = session_body(&api).await?;
    assert!(has(&body, "capabilities", "UPDATE", "BACKUP"), "{body}");
    assert!(
        has(&body, "capabilities", "READ", "BACKUP"),
        "any-object read backup stays a capability: {body}"
    );
    assert!(
        has(&body, "ui_capabilities", "READ", "BACKUP"),
        "export remains the plain backup read entry: {body}"
    );
    assert!(
        !has(&body, "ui_capabilities", "UPDATE", "BACKUP"),
        "backup update alone must not advertise restore: {body}"
    );

    let restore_grants = [
        (json!(["READ", "UPDATE"]), json!(["BACKUP"]), json!(["*"])),
        (json!(["MANAGE_POLICIES"]), json!(["POLICY"]), json!(["*"])),
        (json!(["MANAGE_ROLES"]), json!(["ROLE"]), json!(["*"])),
    ];
    let username =
        seed_multi_policy_principal(&admin, "pip664-restore-full", &restore_grants).await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let api = Api::new(&harness.app, &cookie);
    let body = session_body(&api).await?;
    assert!(
        has(&body, "ui_capabilities", "UPDATE", "BACKUP"),
        "the complete restore composite must advertise restore: {body}"
    );

    let only_policies = [
        (json!(["READ", "UPDATE"]), json!(["BACKUP"]), json!(["*"])),
        (json!(["MANAGE_POLICIES"]), json!(["POLICY"]), json!(["*"])),
    ];
    let username =
        seed_multi_policy_principal(&admin, "pip664-restore-no-roles", &only_policies).await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let body = session_body(&Api::new(&harness.app, &cookie)).await?;
    assert!(
        !has(&body, "ui_capabilities", "UPDATE", "BACKUP"),
        "missing role management must keep restore unavailable: {body}"
    );

    let only_roles = [
        (json!(["READ", "UPDATE"]), json!(["BACKUP"]), json!(["*"])),
        (json!(["MANAGE_ROLES"]), json!(["ROLE"]), json!(["*"])),
    ];
    let username =
        seed_multi_policy_principal(&admin, "pip664-restore-no-policies", &only_roles).await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let body = session_body(&Api::new(&harness.app, &cookie)).await?;
    assert!(
        !has(&body, "ui_capabilities", "UPDATE", "BACKUP"),
        "missing policy management must keep restore unavailable: {body}"
    );

    // --- Proxy-node administration composite ------------------------------
    let proxy_actions = json!(["READ", "CREATE", "UPDATE", "DELETE"]);
    let username = seed_multi_policy_principal(
        &admin,
        "pip664-proxy-no-secret",
        &[(proxy_actions.clone(), json!(["PROXY_NODE"]), json!(["*"]))],
    )
    .await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let body = session_body(&Api::new(&harness.app, &cookie)).await?;
    assert!(
        has(&body, "ui_capabilities", "READ", "PROXY_NODE"),
        "plain proxy read stays an entry: {body}"
    );
    for action in ["CREATE", "UPDATE", "DELETE"] {
        assert!(
            has(&body, "capabilities", action, "PROXY_NODE"),
            "any-object {action} stays a capability: {body}"
        );
        assert!(
            !has(&body, "ui_capabilities", action, "PROXY_NODE"),
            "{action} without the secret guard must not be administration: {body}"
        );
    }

    let username = seed_multi_policy_principal(
        &admin,
        "pip664-proxy-complete",
        &[
            (proxy_actions, json!(["PROXY_NODE"]), json!(["*"])),
            (json!(["SECRET"]), json!(["SECRET_VARIABLE"]), json!(["*"])),
        ],
    )
    .await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let body = session_body(&Api::new(&harness.app, &cookie)).await?;
    for action in ["READ", "CREATE", "UPDATE", "DELETE"] {
        assert!(
            has(&body, "ui_capabilities", action, "PROXY_NODE"),
            "complete proxy administration must include {action}: {body}"
        );
    }

    // --- Same-user co-present bearer normalizes to the cookie session ------
    let username = seed_multi_policy_principal(
        &admin,
        "pip664-session-bearer",
        &[
            (json!(["READ"]), json!(["USER"]), json!(["*"])),
            (json!(["READ"]), json!(["BACKUP"]), json!(["*"])),
        ],
    )
    .await?;
    let (cookie, _) = post_login(&harness.app, &username).await?;
    let api = Api::new(&harness.app, &cookie);
    let (status, token) = api
        .call(
            "POST",
            API_TOKENS,
            Some(json!({
                "name": format!("pip664-same-user-{}", unique_suffix()),
                "scopes": [{"action": "read", "resource_type": "user"}],
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    let token_value = token["token_value"]
        .as_str()
        .ok_or("same-user token value is missing")?
        .to_string();

    let cookie_only = session_body(&api).await?;
    let (status, bytes) = request_with_auth(
        &harness.app,
        "GET",
        ME,
        None,
        Some(cookie.as_str()),
        Some(token_value.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let with_bearer: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        with_bearer["ui_capabilities"], cookie_only["ui_capabilities"],
        "a same-user bearer must not narrow session UI metadata"
    );
    assert_eq!(
        with_bearer["capabilities"], cookie_only["capabilities"],
        "a same-user bearer must not alter the capability grid"
    );
    assert!(
        has(&with_bearer, "ui_capabilities", "READ", "BACKUP"),
        "the limited bearer scope must not remove the session backup entry: {with_bearer}"
    );

    isolated_app::shutdown(harness).await
}

/// Webhook subscription create/delete are enforced by the owning routes, so the
/// PAT vocabulary must advertise them — but a token may still only select a pair
/// its issuer actually holds, and an already-issued read-only token must stay
/// unable to create or delete.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn webhook_pat_scope_matches_existing_crud_ceiling() -> TestResult {
    let harness = isolated_app::harness("pip664_webhook_pat", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());

    // The catalog is the wire advertisement the token picker reads.
    let catalog = admin.ok("GET", SCOPE_CATALOG, None).await?;
    let values: Vec<&str> = catalog["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("value").and_then(Value::as_str))
        .collect();
    assert!(values.contains(&"create:webhook"), "catalog: {catalog}");
    assert!(values.contains(&"delete:webhook"), "catalog: {catalog}");

    // A user who may only READ webhooks can express that pair, but neither
    // create nor delete: the issuer ceiling still intersects the request.
    let (read_only_name, _) = seed_principal(
        &admin,
        "pip664-webhook-reader",
        json!(["READ"]),
        json!(["WEBHOOK"]),
        json!(["*"]),
    )
    .await?;
    let (read_only_cookie, _) = post_login(&harness.app, &read_only_name).await?;
    let read_only = Api::new(&harness.app, &read_only_cookie);

    for action in ["create", "delete"] {
        let (status, _) = read_only
            .call(
                "POST",
                API_TOKENS,
                Some(json!({
                    "name": format!("pip664-denied-{action}-{}", unique_suffix()),
                    "scopes": [{"action": action, "resource_type": "webhook"}],
                })),
            )
            .await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{action}:webhook exceeds a read-only issuer's ceiling"
        );
    }

    let (status, read_token) = read_only
        .call(
            "POST",
            API_TOKENS,
            Some(json!({
                "name": format!("pip664-reader-token-{}", unique_suffix()),
                "scopes": [{"action": "read", "resource_type": "webhook"}],
            })),
        )
        .await?;
    assert_eq!(status, StatusCode::CREATED);
    let read_token = read_token["token_value"]
        .as_str()
        .ok_or("read-only token value is missing")?
        .to_string();

    // The read-only token authenticates, may list, and is still refused the
    // create/delete handlers by the canonical token-scope ceiling.
    let webhook_body = json!({
        "name": format!("pip664-token-webhook-{}", unique_suffix()),
        "target_url": "https://example.test/hook",
        "event_types": ["device.created"],
        "enabled": true,
    });
    let body = webhook_body.to_string();
    let (status, _) = request_with_auth(
        &harness.app,
        "POST",
        WEBHOOKS,
        Some(body.as_str()),
        None,
        Some(read_token.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a read-only token must not create webhooks"
    );
    let (status, _) = request_with_auth(
        &harness.app,
        "DELETE",
        &format!("{WEBHOOKS}/{}", Uuid::now_v7()),
        None,
        None,
        Some(read_token.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a read-only token must not delete webhooks"
    );

    // A user holding the enforced CRUD actions can select both new pairs.
    let (crud_name, _) = seed_principal(
        &admin,
        "pip664-webhook-admin",
        json!(["READ", "CREATE", "UPDATE", "DELETE"]),
        json!(["WEBHOOK"]),
        json!(["*"]),
    )
    .await?;
    let (crud_cookie, _) = post_login(&harness.app, &crud_name).await?;
    let crud = Api::new(&harness.app, &crud_cookie);
    let (status, _) = crud
        .call(
            "POST",
            API_TOKENS,
            Some(json!({
                "name": format!("pip664-crud-token-{}", unique_suffix()),
                "scopes": [
                    {"action": "create", "resource_type": "webhook"},
                    {"action": "delete", "resource_type": "webhook"},
                ],
            })),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "both webhook CRUD pairs must be selectable within the issuer ceiling"
    );

    isolated_app::shutdown(harness).await
}

/// The eight playbook setup lists the sidebar, tab strip and route guards key on
/// `READ` with `scope: "entry"`. Each owning handler requires an authenticated
/// user and guards the bare resource type (`ensure_access(..., None)`) with no
/// row filtering, so the session metadata must report the collection decision:
/// present for a global grant, absent for a row-scoped one — and the real list
/// route must agree in both directions. A bearer token's scope ceiling narrows
/// the route without rewriting the cookie session's metadata, and revoking the
/// binding removes both the entry and the route authority.
const PLAYBOOK_LIST_SURFACES: &[(&str, &str)] = &[
    ("PLAYBOOK_PROJECT", "/api/v1/playbooks/projects"),
    ("PLAYBOOK_JOB_TEMPLATE", "/api/v1/playbooks/job-templates"),
    (
        "PLAYBOOK_EXECUTION_ENVIRONMENT",
        "/api/v1/playbooks/execution-environments",
    ),
    ("PLAYBOOK_RUN_GROUP", "/api/v1/playbooks/run-groups"),
    ("PLAYBOOK_TARGET_SET", "/api/v1/playbooks/target-sets"),
    ("PLAYBOOK_ASSIGNMENT", "/api/v1/playbooks/assignments"),
    ("PLAYBOOK_SCHEDULE", "/api/v1/playbooks/schedules"),
    ("SERVICE_PRINCIPAL", "/api/v1/playbooks/service-principals"),
];

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn playbook_entries_follow_the_list_route_collection_guard() -> TestResult {
    let harness = isolated_app::harness("pip664_playbook_entries", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());

    let playbook_resource_types: Vec<&str> = PLAYBOOK_LIST_SURFACES
        .iter()
        .map(|(resource_type, _)| *resource_type)
        .collect();
    let resource_types = json!(playbook_resource_types);

    // --- A global grant opens every entry and its real list route ----------
    let username = format!("pip664-playbooks-global-{}", unique_suffix());
    let user_id = seed_user(&admin, &username).await?;
    let role_id = seed_role(&admin, "pip664-playbooks-global").await?;
    seed_policy(
        &admin,
        "pip664-playbooks-global",
        json!(["READ"]),
        resource_types.clone(),
        json!(["*"]),
        json!([format!("role:{role_id}")]),
    )
    .await?;
    let assignment_id = assign_role(&admin, &user_id, &role_id).await?;
    let (cookie, login) = post_login(&harness.app, &username).await?;
    let api = Api::new(&harness.app, &cookie);
    let global_body = session_body(&api).await?;
    for &(resource_type, uri) in PLAYBOOK_LIST_SURFACES {
        assert!(
            has(&login, "ui_capabilities", "READ", resource_type),
            "the login response must carry the {resource_type} entry: {login}"
        );
        assert!(
            has(&global_body, "capabilities", "READ", resource_type),
            "the global read stays an any-object capability for {resource_type}: {global_body}"
        );
        assert!(
            has(&global_body, "ui_capabilities", "READ", resource_type),
            "the session metadata must carry the {resource_type} entry: {global_body}"
        );
        api.ok("GET", uri, None).await?;
    }

    // --- A row-scoped grant is a capability, never a collection entry ------
    let scoped_username = format!("pip664-playbooks-scoped-{}", unique_suffix());
    let scoped_user_id = seed_user(&admin, &scoped_username).await?;
    let scoped_role_id = seed_role(&admin, "pip664-playbooks-scoped").await?;
    let scoped_resources: Vec<String> = PLAYBOOK_LIST_SURFACES
        .iter()
        .map(|(resource_type, _)| format!("{}:{}", resource_type.to_lowercase(), Uuid::now_v7()))
        .collect();
    seed_policy(
        &admin,
        "pip664-playbooks-scoped",
        json!(["READ"]),
        resource_types.clone(),
        json!(scoped_resources),
        json!([format!("role:{scoped_role_id}")]),
    )
    .await?;
    assign_role(&admin, &scoped_user_id, &scoped_role_id).await?;
    let (scoped_cookie, _) = post_login(&harness.app, &scoped_username).await?;
    let scoped = Api::new(&harness.app, &scoped_cookie);
    let scoped_body = session_body(&scoped).await?;
    for &(resource_type, uri) in PLAYBOOK_LIST_SURFACES {
        assert!(
            has(&scoped_body, "capabilities", "READ", resource_type),
            "the row-scoped grant stays an any-object capability for {resource_type}: {scoped_body}"
        );
        assert!(
            !has(&scoped_body, "ui_capabilities", "READ", resource_type),
            "a row-scoped grant must not open the {resource_type} collection entry: {scoped_body}"
        );
        let (status, value) = scoped.call("GET", uri, None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "the {resource_type} list route guards the whole collection: {value}"
        );
    }

    // --- An object-scoped deny still vetoes that collection entry ----------
    let denied_username = format!("pip664-playbooks-denied-{}", unique_suffix());
    let denied_user_id = seed_user(&admin, &denied_username).await?;
    let denied_role_id = seed_role(&admin, "pip664-playbooks-denied").await?;
    let denied_subject = json!([format!("role:{denied_role_id}")]);
    seed_policy(
        &admin,
        "pip664-playbooks-denied-allow",
        json!(["READ"]),
        resource_types.clone(),
        json!(["*"]),
        denied_subject.clone(),
    )
    .await?;
    seed_policy_with_effect(
        &admin,
        "pip664-playbooks-denied",
        "deny",
        json!(["READ"]),
        json!(["PLAYBOOK_SCHEDULE"]),
        json!([format!("playbook_schedule:{}", Uuid::now_v7())]),
        denied_subject,
    )
    .await?;
    assign_role(&admin, &denied_user_id, &denied_role_id).await?;
    let (denied_cookie, _) = post_login(&harness.app, &denied_username).await?;
    let denied = Api::new(&harness.app, &denied_cookie);
    let denied_body = session_body(&denied).await?;
    assert!(
        !has(&denied_body, "ui_capabilities", "READ", "PLAYBOOK_SCHEDULE"),
        "an object-scoped deny must veto the schedule entry: {denied_body}"
    );
    assert!(
        has(&denied_body, "ui_capabilities", "READ", "PLAYBOOK_PROJECT"),
        "the deny names one type and leaves the others readable: {denied_body}"
    );
    let (status, value) = denied
        .call("GET", "/api/v1/playbooks/schedules", None)
        .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the deny must hold on the real schedule list route: {value}"
    );

    // --- A bearer ceiling narrows the route, not the cookie session --------
    let (status, token) = api
        .call(
            "POST",
            API_TOKENS,
            Some(json!({
                "name": format!("pip664-playbooks-token-{}", unique_suffix()),
                "scopes": [{"action": "read", "resource_type": "playbook_project"}],
            })),
        )
        .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "issuer may mint its own read scope"
    );
    let token_value = token["token_value"]
        .as_str()
        .ok_or("created playbook token value is missing")?
        .to_string();

    let (status, _) = request_with_auth(
        &harness.app,
        "GET",
        "/api/v1/playbooks/projects",
        None,
        None,
        Some(token_value.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the token's own read scope opens the project list"
    );
    let (status, _) = request_with_auth(
        &harness.app,
        "GET",
        "/api/v1/playbooks/job-templates",
        None,
        None,
        Some(token_value.as_str()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the token ceiling must keep the sibling list closed"
    );

    let (status, bytes) = request_with_auth(
        &harness.app,
        "GET",
        ME,
        None,
        Some(cookie.as_str()),
        Some(token_value.as_str()),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let with_bearer: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        with_bearer["ui_capabilities"], global_body["ui_capabilities"],
        "a same-user bearer must not narrow the session playbook entries"
    );

    // --- Revoking the binding removes the entry and the route authority ----
    admin
        .ok("DELETE", &format!("{ASSIGNMENTS}/{assignment_id}"), None)
        .await?;
    let (revoked_cookie, revoked_login) = post_login(&harness.app, &username).await?;
    assert!(
        !has(
            &revoked_login,
            "ui_capabilities",
            "READ",
            "PLAYBOOK_PROJECT"
        ),
        "the revoked grant must not survive in the login metadata: {revoked_login}"
    );
    let revoked = Api::new(&harness.app, &revoked_cookie);
    let revoked_body = session_body(&revoked).await?;
    for &(resource_type, uri) in PLAYBOOK_LIST_SURFACES {
        assert!(
            !has(&revoked_body, "ui_capabilities", "READ", resource_type),
            "the revoked grant must drop the {resource_type} entry: {revoked_body}"
        );
        let (status, value) = revoked.call("GET", uri, None).await?;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "the revoked grant must close the {resource_type} list route: {value}"
        );
    }

    isolated_app::shutdown(harness).await
}

/// PIP-475: the saved selection preview and the live sample record both ask the
/// collection-wide inventory `Execute` question before observing a provider.
/// The session reports that one decision, and the preview route answers with the
/// same verdict: a global grant reaches the version lookup while an object-scoped
/// grant is refused by the collection guard before it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn selection_preview_entry_tracks_collection_execute() -> TestResult {
    let harness = isolated_app::harness("pip475_selection_preview", 8).await?;
    let admin = Api::new(&harness.app, harness.cookie.as_str());
    // A well-formed version nobody saved: the collection guard runs first, so a
    // denied actor sees 403 and an admitted one sees the version's 404.
    let preview = format!(
        "/api/v1/sync/mapping-configurations/{}:1/selection-preview",
        Uuid::now_v7()
    );

    // --- A global grant opens the entry and the preview guard --------------
    let (global_name, _) = seed_principal(
        &admin,
        "pip475-preview-global",
        json!(["EXECUTE"]),
        json!(["INVENTORY"]),
        json!(["*"]),
    )
    .await?;
    let (global_cookie, global_login) = post_login(&harness.app, &global_name).await?;
    assert!(
        has(&global_login, "ui_capabilities", "EXECUTE", "INVENTORY"),
        "the login response must carry the inventory execute entry: {global_login}"
    );
    let global = Api::new(&harness.app, &global_cookie);
    let body = session_body(&global).await?;
    assert!(
        has(&body, "capabilities", "EXECUTE", "INVENTORY"),
        "a global execute stays an any-object capability: {body}"
    );
    assert!(
        has(&body, "ui_capabilities", "EXECUTE", "INVENTORY"),
        "the session metadata must carry the inventory execute entry: {body}"
    );
    let (status, value) = global.call("POST", &preview, None).await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the collection guard passed; only the unknown version is missing: {value}"
    );

    // --- An object-scoped grant is never the collection entry --------------
    let (scoped_name, _) = seed_principal(
        &admin,
        "pip475-preview-scoped",
        json!(["EXECUTE"]),
        json!(["INVENTORY"]),
        json!([format!("inventory:{}", Uuid::now_v7())]),
    )
    .await?;
    let (scoped_cookie, scoped_login) = post_login(&harness.app, &scoped_name).await?;
    assert!(
        !has(&scoped_login, "ui_capabilities", "EXECUTE", "INVENTORY"),
        "an object-scoped execute must not open the entry: {scoped_login}"
    );
    let scoped = Api::new(&harness.app, &scoped_cookie);
    let scoped_body = session_body(&scoped).await?;
    assert!(
        has(&scoped_body, "capabilities", "EXECUTE", "INVENTORY"),
        "the scoped grant stays an any-object capability: {scoped_body}"
    );
    let (status, value) = scoped.call("POST", &preview, None).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the preview guards the whole collection, so the entry and the route agree: {value}"
    );

    isolated_app::shutdown(harness).await
}
