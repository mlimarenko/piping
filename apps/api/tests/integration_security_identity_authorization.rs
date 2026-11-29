//! PIP-637: identity and access administration requires explicit global
//! management authority.
//!
//! The `admin_access_control` routes authorized their writes with a type-level
//! check on the object's *lifecycle* action (`UPDATE` on USER, `CREATE` on ROLE,
//! `UPDATE` on POLICY). That check never asked whether the caller may administer
//! access at all: any grant that covered the user collection could reset an
//! administrator's credential or rebind its external identity, and any grant
//! that covered role or policy lifecycle could hand out the administrator role
//! or widen a policy into unrestricted grants.
//!
//! These tests drive the real REST surface of an isolated instance and pin the
//! authority each write needs, the negative space that must stay open (cosmetic
//! profile edits, delegated assignment of one subordinate role), and the curated
//! `access-administrator` flow that must keep working.
//!
//! Each case uses its own isolated database and one of the canonical two spare
//! Redis databases, so the binary is safe to run in parallel with itself.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::http::StatusCode;
use common::{
    TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, login_and_get_cookie, request, unique_suffix,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Credential for the throwaway accounts this suite drives.
const LIMITED_PASSWORD: &str = "identity-limited-123456";

const USERS: &str = "/api/v1/admin/access-control/users";
const USERS_BULK: &str = "/api/v1/admin/access-control/users/bulk";
const ROLES: &str = "/api/v1/admin/access-control/roles";
const ROLES_BULK: &str = "/api/v1/admin/access-control/roles/bulk";
const POLICIES: &str = "/api/v1/admin/access-control/policies";
const POLICIES_BULK: &str = "/api/v1/admin/access-control/policies/bulk";
const GROUPS: &str = "/api/v1/admin/access-control/groups";
const GROUPS_BULK: &str = "/api/v1/admin/access-control/groups/bulk";
const ASSIGNMENTS: &str = "/api/v1/admin/access-control/role-assignments";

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

    async fn expect(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> TestResult<Value> {
        let (status, value) = self.call(method, uri, body).await?;
        assert_eq!(
            status, expected,
            "{method} {uri} answered {status} instead of {expected}: {value}"
        );
        Ok(value)
    }

    async fn ok(&self, method: &str, uri: &str, body: Option<Value>) -> TestResult<Value> {
        self.expect(method, uri, body, StatusCode::OK).await
    }

    async fn forbidden(&self, method: &str, uri: &str, body: Option<Value>) -> TestResult<Value> {
        self.expect(method, uri, body, StatusCode::FORBIDDEN).await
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

async fn login(app: &axum::Router, username: &str) -> TestResult<String> {
    login_and_get_cookie(app, username, LIMITED_PASSWORD)
        .await
        .ok_or_else(|| format!("login as {username}").into())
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

async fn seed_policy(
    admin: &Api<'_>,
    label: &str,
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
                "effect": "allow",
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

async fn assign_role(admin: &Api<'_>, user_id: &str, role_id: &str) -> TestResult<Value> {
    admin
        .ok(
            "POST",
            ASSIGNMENTS,
            Some(json!({"user_id": user_id, "group_id": null, "role_id": role_id})),
        )
        .await
}

/// Create an account, grant it one role carrying exactly one policy, and return
/// the logged-in caller together with the account id.
async fn seed_principal(
    app: &axum::Router,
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
    let cookie = login(app, &username).await?;
    Ok((cookie, user_id))
}

async fn admin_id(pool: &PgPool) -> TestResult<String> {
    let id: Uuid = sqlx::query_scalar("SELECT id FROM identity_user WHERE username = $1")
        .bind(TEST_ADMIN_USERNAME)
        .fetch_one(pool)
        .await?;
    Ok(id.to_string())
}

async fn role_id_by_name(pool: &PgPool, name: &str) -> TestResult<String> {
    let id: Uuid = sqlx::query_scalar("SELECT id FROM rbac_role WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await?;
    Ok(id.to_string())
}

async fn stored_user(pool: &PgPool, user_id: &str) -> TestResult<(String, String, Option<String>)> {
    let id = Uuid::parse_str(user_id)?;
    let row = sqlx::query_as::<_, (String, String, Option<String>)>(
        "SELECT username, auth_source, external_id FROM identity_user WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Collection-wide `UPDATE` on USER is profile administration. It must not reach
/// a credential or an identity binding on any account, including the
/// administrator's, and it must not be smuggled through a bulk payload.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn identity_administration_requires_collection_role_authority() -> TestResult {
    let harness = isolated_app::harness("pip637_identity", 2).await?;
    let pool = &harness.state.db_pool;
    let admin = Api::new(&harness.app, harness.cookie.as_str());
    let admin_user = admin_id(pool).await?;

    let victim_name = format!("pip637-victim-{}", unique_suffix());
    let victim = seed_user(&admin, &victim_name).await?;
    let (_, _, victim_external) = stored_user(pool, &victim).await?;

    let (cookie, _) = seed_principal(
        &harness.app,
        &admin,
        "pip637-updater",
        json!(["READ", "UPDATE"]),
        json!(["USER"]),
        json!(["*"]),
    )
    .await?;
    let updater = Api::new(&harness.app, &cookie);

    // Cosmetic edits stay on the object-scoped UPDATE.
    let renamed = format!("pip637-renamed-{}", unique_suffix());
    let mut profile = local_user(&renamed);
    profile["status"] = json!("inactive");
    let updated = updater
        .ok("PUT", &format!("{USERS}/{victim}"), Some(profile))
        .await?;
    assert_eq!(updated["username"], json!(renamed));
    let (stored_name, _, _) = stored_user(pool, &victim).await?;
    assert_eq!(stored_name, renamed, "cosmetic edit must persist");

    // A credential write on that same, reachable account is identity
    // administration: the grant covers the user collection but not role
    // authority, so it is refused even though its scope would match.
    updater
        .forbidden(
            "PUT",
            &format!("{USERS}/{victim}"),
            Some(user_with_credential(&renamed)),
        )
        .await?;
    updater
        .forbidden(
            "PUT",
            &format!("{USERS}/{victim}/password"),
            Some(json!({"mode": "manual", "password": "identity-rotated-123456"})),
        )
        .await?;

    // So is rebinding its external identity.
    let mut rebound = local_user(&renamed);
    rebound["external_id"] = json!("spoofed-subject");
    updater
        .forbidden("PUT", &format!("{USERS}/{victim}"), Some(rebound))
        .await?;
    let (_, _, after_attempt) = stored_user(pool, &victim).await?;
    assert_eq!(
        after_attempt, victim_external,
        "a refused identity rebinding must write nothing"
    );

    // The administrator's account is the target that matters.
    let (admin_name, _, admin_external) = stored_user(pool, &admin_user).await?;
    let mut admin_profile = local_user(&admin_name);
    admin_profile["external_id"] = json!("spoofed-admin-subject");
    updater
        .forbidden("PUT", &format!("{USERS}/{admin_user}"), Some(admin_profile))
        .await?;
    updater
        .forbidden(
            "PUT",
            &format!("{USERS}/{admin_user}"),
            Some(user_with_credential(&admin_name)),
        )
        .await?;
    updater
        .forbidden(
            "PUT",
            &format!("{USERS}/{admin_user}/password"),
            Some(json!({"mode": "manual", "password": "identity-takeover-123456"})),
        )
        .await?;

    let (_, _, admin_after) = stored_user(pool, &admin_user).await?;
    assert_eq!(
        admin_after, admin_external,
        "the administrator's identity binding must be untouched"
    );
    assert!(
        login_and_get_cookie(&harness.app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
            .await
            .is_some(),
        "the administrator must still sign in with the unchanged credential"
    );

    // The same caller with CREATE/DELETE over the collection must not reach
    // identity administration through the bulk route either.
    let (bulk_cookie, _) = seed_principal(
        &harness.app,
        &admin,
        "pip637-bulk-manager",
        json!(["CREATE", "READ", "UPDATE", "DELETE"]),
        json!(["USER"]),
        json!(["*"]),
    )
    .await?;
    let bulk_manager = Api::new(&harness.app, &bulk_cookie);

    // Profile provisioning without a credential or external identity is open.
    let plain = format!("pip637-plain-{}", unique_suffix());
    bulk_manager
        .ok("POST", USERS, Some(local_user(&plain)))
        .await?;
    let plain_bulk = format!("pip637-plain-bulk-{}", unique_suffix());
    bulk_manager
        .ok(
            "POST",
            USERS_BULK,
            Some(json!({"create": [local_user(&plain_bulk)]})),
        )
        .await?;

    let secret = format!("pip637-secret-{}", unique_suffix());
    bulk_manager
        .forbidden("POST", USERS, Some(user_with_credential(&secret)))
        .await?;
    let mut bound = local_user(&format!("pip637-bound-{}", unique_suffix()));
    bound["auth_source"] = json!("oidc");
    bound["external_id"] = json!("spoofed-oidc-subject");
    bulk_manager
        .forbidden("POST", USERS, Some(bound.clone()))
        .await?;
    bulk_manager
        .forbidden("POST", USERS_BULK, Some(json!({"create": [bound]})))
        .await?;

    let mut admin_rebound = local_user(&admin_name);
    admin_rebound["external_id"] = json!("spoofed-admin-subject");
    bulk_manager
        .forbidden(
            "POST",
            USERS_BULK,
            Some(json!({"update": [{"id": admin_user, "data": admin_rebound}]})),
        )
        .await?;
    let (_, _, admin_bulk_after) = stored_user(pool, &admin_user).await?;
    assert_eq!(
        admin_bulk_after, admin_external,
        "a refused bulk identity write must apply nothing"
    );
    let provisioned: i64 =
        sqlx::query_scalar("SELECT count(*) FROM identity_user WHERE username = $1")
            .bind(&secret)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        provisioned, 0,
        "the refused credential provisioning must not create the account"
    );

    isolated_app::shutdown(harness).await
}

/// Policy mutation, role assignment and group binding are grant-surface writes:
/// each needs the collection-wide management action, whatever object a narrower
/// grant names. The curated `access-administrator` must keep all of it.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis fixtures"]
async fn access_administration_requires_collection_policy_and_role_authority() -> TestResult {
    let harness = isolated_app::harness("pip637_access", 3).await?;
    let pool = &harness.state.db_pool;
    let admin = Api::new(&harness.app, harness.cookie.as_str());

    // A grant scoped to one policy never authorizes changing it: an editor could
    // otherwise widen that policy into unrestricted grants.
    let target = seed_policy(
        &admin,
        "pip637-benign",
        json!(["READ"]),
        json!(["CONNECTION_TARGET"]),
        json!(["*"]),
        json!([]),
    )
    .await?;
    let (cookie, _) = seed_principal(
        &harness.app,
        &admin,
        "pip637-policy-manager",
        json!(["CREATE", "READ", "UPDATE", "DELETE", "MANAGE_POLICIES"]),
        json!(["POLICY"]),
        json!([format!("policy:{target}")]),
    )
    .await?;
    let policy_manager = Api::new(&harness.app, &cookie);

    let widened = json!({
        "name": format!("pip637-widened-{}", unique_suffix()),
        "description": null,
        "effect": "allow",
        "actions": ["READ", "UPDATE", "DELETE"],
        "resource_types": ["CONNECTION_TARGET"],
        "constraints": null,
        "subjects": [],
        "resources": ["*"],
        "enabled": true,
    });
    policy_manager
        .forbidden(
            "PUT",
            &format!("{POLICIES}/{target}"),
            Some(widened.clone()),
        )
        .await?;
    policy_manager
        .forbidden("POST", &format!("{POLICIES}/{target}/disable"), None)
        .await?;
    policy_manager
        .forbidden("POST", &format!("{POLICIES}/{target}/enable"), None)
        .await?;
    policy_manager
        .forbidden("DELETE", &format!("{POLICIES}/{target}"), None)
        .await?;
    let mut fresh = widened.clone();
    fresh["name"] = json!(format!("pip637-new-{}", unique_suffix()));
    policy_manager
        .forbidden("POST", POLICIES, Some(fresh))
        .await?;
    policy_manager
        .forbidden(
            "POST",
            POLICIES_BULK,
            Some(json!({"create": [widened.clone()]})),
        )
        .await?;
    policy_manager
        .forbidden(
            "POST",
            POLICIES_BULK,
            Some(json!({"update": [{"id": target, "data": widened}]})),
        )
        .await?;

    let unchanged = admin
        .ok("GET", &format!("{POLICIES}/{target}"), None)
        .await?;
    assert_eq!(
        unchanged["actions"],
        json!(["READ"]),
        "the policy grants must be untouched by the refused edits"
    );
    assert_eq!(unchanged["enabled"], json!(true));

    // A grant naming one role may hand out exactly that role and nothing more.
    let subordinate = seed_role(&admin, "pip637-subordinate").await?;
    let administrator = role_id_by_name(pool, "test-admin-role").await?;
    let (cookie, principal) = seed_principal(
        &harness.app,
        &admin,
        "pip637-role-manager",
        json!(["CREATE", "READ", "UPDATE", "DELETE", "MANAGE_ROLES"]),
        json!(["ROLE"]),
        json!([format!("role:{subordinate}")]),
    )
    .await?;
    let role_manager = Api::new(&harness.app, &cookie);
    role_manager
        .ok(
            "POST",
            ASSIGNMENTS,
            Some(json!({"user_id": principal, "group_id": null, "role_id": subordinate})),
        )
        .await?;
    role_manager
        .forbidden(
            "POST",
            ASSIGNMENTS,
            Some(json!({"user_id": principal, "group_id": null, "role_id": administrator})),
        )
        .await?;
    role_manager
        .forbidden(
            "POST",
            ROLES,
            Some(json!({"name": format!("pip637-role-{}", unique_suffix()), "description": null})),
        )
        .await?;
    role_manager
        .forbidden(
            "POST",
            ROLES_BULK,
            Some(
                json!({"create": [{"name": format!("pip637-role-bulk-{}", unique_suffix()), "description": null}]}),
            ),
        )
        .await?;

    // Group membership resolves from `external_id` at login, so redirecting a
    // privileged group's binding is role administration too.
    let group_name = format!("pip637-privileged-{}", unique_suffix());
    let privileged = admin
        .ok(
            "POST",
            GROUPS,
            Some(json!({"name": group_name.clone(), "external_id": "oidc-operators"})),
        )
        .await?;
    let privileged_id = privileged["id"]
        .as_str()
        .ok_or("privileged group id")?
        .to_string();
    let (cookie, _) = seed_principal(
        &harness.app,
        &admin,
        "pip637-group-manager",
        json!(["CREATE", "READ", "UPDATE", "DELETE"]),
        json!(["GROUP"]),
        json!(["*"]),
    )
    .await?;
    let group_manager = Api::new(&harness.app, &cookie);
    group_manager
        .forbidden(
            "PUT",
            &format!("{GROUPS}/{privileged_id}"),
            Some(json!({"name": group_name, "external_id": "oidc-attacker"})),
        )
        .await?;
    group_manager
        .forbidden(
            "POST",
            GROUPS,
            Some(json!({"name": format!("pip637-new-{}", unique_suffix()), "external_id": "oidc-attacker"})),
        )
        .await?;
    group_manager
        .forbidden(
            "POST",
            GROUPS_BULK,
            Some(json!({"create": [{"name": format!("pip637-bulk-{}", unique_suffix()), "external_id": "oidc-attacker"}]})),
        )
        .await?;
    let binding: Option<String> =
        sqlx::query_scalar("SELECT external_id FROM identity_group WHERE id = $1")
            .bind(Uuid::parse_str(&privileged_id)?)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        binding.as_deref(),
        Some("oidc-operators"),
        "a refused group edit must not redirect the provider binding"
    );

    // The curated access administrator holds both management actions and
    // collection-wide user/group administration: every guarded route must still
    // answer it.
    let access_admin_name = format!("pip637-access-admin-{}", unique_suffix());
    let access_admin_id = seed_user(&admin, &access_admin_name).await?;
    let curated = role_id_by_name(pool, "access-administrator").await?;
    assign_role(&admin, &access_admin_id, &curated).await?;
    let cookie = login(&harness.app, &access_admin_name).await?;
    let access_admin = Api::new(&harness.app, &cookie);

    let provisioned_name = format!("pip637-provisioned-{}", unique_suffix());
    let provisioned = access_admin
        .ok("POST", USERS, Some(user_with_credential(&provisioned_name)))
        .await?;
    let provisioned_id = provisioned["id"]
        .as_str()
        .ok_or("provisioned user id")?
        .to_string();
    access_admin
        .ok(
            "PUT",
            &format!("{USERS}/{provisioned_id}/password"),
            Some(json!({"mode": "manual", "password": "identity-rotated-654321"})),
        )
        .await?;
    let mut rebound = local_user(&provisioned_name);
    rebound["external_id"] = json!(format!("directory-{}", unique_suffix()));
    access_admin
        .ok("PUT", &format!("{USERS}/{provisioned_id}"), Some(rebound))
        .await?;

    let role_id = seed_role(&access_admin, "pip637-curated-role").await?;
    let policy_id = seed_policy(
        &access_admin,
        "pip637-curated-policy",
        json!(["READ"]),
        json!(["CONNECTION_TARGET"]),
        json!(["*"]),
        json!([]),
    )
    .await?;
    access_admin
        .ok(
            "PUT",
            &format!("{POLICIES}/{policy_id}"),
            Some(json!({
                "name": format!("pip637-curated-policy-{}", unique_suffix()),
                "description": "edited by the access administrator",
                "effect": "allow",
                "actions": ["READ"],
                "resource_types": ["CONNECTION_TARGET"],
                "constraints": null,
                "subjects": [],
                "resources": ["*"],
                "enabled": true,
            })),
        )
        .await?;
    access_admin
        .ok("POST", &format!("{POLICIES}/{policy_id}/disable"), None)
        .await?;
    access_admin
        .ok("POST", &format!("{POLICIES}/{policy_id}/enable"), None)
        .await?;
    assign_role(&access_admin, &provisioned_id, &role_id).await?;

    let group = access_admin
        .ok(
            "POST",
            GROUPS,
            Some(json!({"name": format!("pip637-group-{}", unique_suffix()), "external_id": "oidc-directory"})),
        )
        .await?;
    let group_id = group["id"].as_str().ok_or("group id")?.to_string();
    access_admin
        .ok(
            "PUT",
            &format!("{GROUPS}/{group_id}"),
            Some(json!({"name": format!("pip637-group-renamed-{}", unique_suffix()), "external_id": "oidc-directory-2"})),
        )
        .await?;

    isolated_app::shutdown(harness).await
}
