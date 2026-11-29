//! PIP-368: VLAN translation policies and rules are read through their own
//! typed Inventory row predicates.
//!
//! `ipam.vlantranslationpolicy` and `ipam.vlantranslationrule` are registered
//! coarse public types with no declared attribute keys, so each row predicate is
//! the identity plus the `object_type` discriminator. The policy's `owner_name`
//! follows the readable row because `users.owner` is an admin-owned label model;
//! the rule's `policy_name` is a referenced label decided by the policy class's
//! own typed `Read`, while the structural `policy_id` always stays.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const POLICIES: &str = "/api/v1/inventory/vlan-translation-policies";
const RULES: &str = "/api/v1/inventory/vlan-translation-rules";
const OWNERS: &str = "/api/v1/inventory/owners";

/// Exact single-object and list row of a policy.
const POLICY_KEYS: [&str; 10] = [
    "comments",
    "created",
    "custom_fields",
    "description",
    "id",
    "last_updated",
    "name",
    "owner_id",
    "owner_name",
    "tags",
];

/// Exact single-object and list row of a rule.
const RULE_KEYS: [&str; 10] = [
    "created",
    "custom_fields",
    "description",
    "id",
    "last_updated",
    "local_vid",
    "policy_id",
    "policy_name",
    "remote_vid",
    "tags",
];

async fn seed_restricted_user(pool: &sqlx::PgPool, prefix: &str) -> TestResult<(Uuid, String)> {
    let user = Uuid::now_v7();
    let username = format!("{prefix}-user-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(user)
    .bind(&username)
    .bind(format!("{username}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(user)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    Ok((user, username))
}

async fn login(app: &Router, username: &str) -> TestResult<String> {
    common::login_and_get_cookie(app, username, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| format!("login failed for {username}").into())
}

async fn publish_policy(app: &Router, admin: &str, body: &Value) -> TestResult<()> {
    let payload = body.to_string();
    let (status, response) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}: {response:?}").into());
    }
    Ok(())
}

/// The resource-level Inventory grant: no typed or object constraint.
fn inventory_allow(user: Uuid, name: &str, actions: &[&str]) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

/// An object-scoped allow/deny on the given `inventory:<id>` resources.
fn inventory_scoped(user: Uuid, name: &str, effect: &str, action: &str, ids: &[Uuid]) -> Value {
    inventory_scoped_actions(user, name, effect, &[action], ids)
}

fn inventory_scoped_actions(
    user: Uuid,
    name: &str,
    effect: &str,
    actions: &[&str],
    ids: &[Uuid],
) -> Value {
    let resources: Vec<String> = ids.iter().map(|id| format!("inventory:{id}")).collect();
    json!({
        "name": name,
        "effect": effect,
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": resources,
        "subjects": [format!("user:{user}")],
        "enabled": true,
    })
}

async fn bump_policy_cache() -> TestResult {
    let client = redis::Client::open(common::redis_url(Some(8))?)?;
    let mut connection = redis::aio::ConnectionManager::new(client).await?;
    let _: i64 = redis::cmd("INCR")
        .arg("access_control:policies:version")
        .query_async(&mut connection)
        .await?;
    Ok(())
}

async fn request(
    app: &Router,
    cookie: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), Some(cookie), None)
            .await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

async fn request_bearer(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResult<(StatusCode, Value)> {
    let payload = body.map(|value| value.to_string());
    let (status, bytes) =
        common::request_with_auth(app, method, path, payload.as_deref(), None, Some(token)).await?;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)?
    };
    Ok((status, value))
}

fn response_keys(body: &Value) -> Vec<String> {
    let mut keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

fn item_ids(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn item(body: &Value, id: Uuid) -> Value {
    body["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == json!(id.to_string()))
        })
        .cloned()
        .unwrap_or(Value::Null)
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

async fn create_owner(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        OWNERS,
        Some(json!({"name": name, "description": ""})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("owner create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("owner id")?)?)
}

async fn create_policy(
    app: &Router,
    cookie: &str,
    name: &str,
    owner: Option<Uuid>,
) -> TestResult<Uuid> {
    let owner_id = owner.map(|id| id.to_string());
    let (status, body) = request(
        app,
        cookie,
        "POST",
        POLICIES,
        Some(json!({"name": name, "description": "", "owner_id": owner_id})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("policy create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("policy id")?)?)
}

async fn create_rule(
    app: &Router,
    cookie: &str,
    policy_id: Uuid,
    local_vid: i16,
    remote_vid: i16,
    description: &str,
) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        RULES,
        Some(json!({
            "policy_id": policy_id.to_string(),
            "local_vid": local_vid,
            "remote_vid": remote_vid,
            "description": description,
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("rule create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("rule id")?)?)
}

async fn owner_name_of(pool: &sqlx::PgPool, id: Uuid) -> TestResult<String> {
    let name: String = sqlx::query_scalar("SELECT name FROM users_owner WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await?;
    Ok(name)
}

/// `(name, owner_id, description)` of one stored policy.
async fn stored_policy(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> TestResult<(String, Option<Uuid>, String)> {
    let row: (String, Option<Uuid>, String) = sqlx::query_as(
        "SELECT name, owner_id, description FROM ipam_vlantranslationpolicy WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// `(policy_id, local_vid, remote_vid, description)` of one stored rule.
async fn stored_rule(pool: &sqlx::PgPool, id: Uuid) -> TestResult<(Uuid, i16, i16, String)> {
    let row: (Uuid, i16, i16, String) = sqlx::query_as(
        "SELECT policy_id, local_vid, remote_vid, description \
         FROM ipam_vlantranslationrule WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

async fn policy_row_count(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlantranslationpolicy WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

async fn rule_row_count(pool: &sqlx::PgPool, description: &str) -> TestResult<i64> {
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ipam_vlantranslationrule WHERE description = $1")
            .bind(description)
            .fetch_one(pool)
            .await?;
    Ok(count)
}

/// Take the `dcim` hardware-graph advisory lock in `holder` and return the
/// holder's backend pid, so a concurrent writer can be observed waiting on it.
async fn hold_hardware_graph(
    holder: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> TestResult<i32> {
    sqlx::query("SELECT dcim_acquire_hardware_graph()")
        .execute(&mut **holder)
        .await?;
    Ok(sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut **holder)
        .await?)
}

/// Deterministic lock-wait predicate: true once a backend blocked by `holder_pid`
/// is waiting for an advisory lock.
async fn await_waiting_on(pool: &sqlx::PgPool, holder_pid: i32) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                 WHERE l.locktype = 'advisory' AND NOT l.granted \
                   AND $1 = ANY(pg_blocking_pids(l.pid)))",
            )
            .bind(holder_pid)
            .fetch_one(pool)
            .await?;
            if waiting {
                return Ok::<(), sqlx::Error>(());
            }
            tokio::task::yield_now().await;
        }
    })
    .await??;
    Ok(())
}

async fn set_policy_enabled(pool: &sqlx::PgPool, name: &str, enabled: bool) -> TestResult {
    let id: Uuid = sqlx::query_scalar("SELECT id FROM rbac_policy WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await?;
    sqlx::query("UPDATE rbac_policy SET enabled = $2 WHERE id = $1")
        .bind(id)
        .bind(enabled)
        .execute(pool)
        .await?;
    bump_policy_cache().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_translation_read_scope_labels_and_totals() -> TestResult {
    let harness = isolated_app::harness("pip368_vlantr", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let owner = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("vlantr-own-{suffix}"),
    )
    .await?;
    let owner_name = owner_name_of(&pool, owner).await?;
    let alpha_name = format!("vlantr-alpha-{suffix}");
    let beta_name = format!("vlantr-beta-{suffix}");
    let alpha = create_policy(&harness.app, &harness.cookie, &alpha_name, Some(owner)).await?;
    let beta = create_policy(&harness.app, &harness.cookie, &beta_name, None).await?;
    let rule_one = create_rule(
        &harness.app,
        &harness.cookie,
        alpha,
        1111,
        2111,
        "alpha rule one",
    )
    .await?;
    let rule_two = create_rule(
        &harness.app,
        &harness.cookie,
        alpha,
        2222,
        2222,
        "alpha rule two",
    )
    .await?;
    let rule_three =
        create_rule(&harness.app, &harness.cookie, beta, 3333, 3333, "beta rule").await?;

    let db_policies: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlantranslationpolicy")
        .fetch_one(&pool)
        .await?;
    let db_rules: i64 = sqlx::query_scalar("SELECT count(*) FROM ipam_vlantranslationrule")
        .fetch_one(&pool)
        .await?;
    assert_eq!(db_policies, 2);
    assert_eq!(db_rules, 3);

    // The admin read is the full canonical projection.
    let (status, policy_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POLICIES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "admin policy detail: {policy_detail}"
    );
    assert_eq!(response_keys(&policy_detail), POLICY_KEYS.to_vec());
    let (stored_name, stored_owner, stored_description) = stored_policy(&pool, alpha).await?;
    assert_eq!(policy_detail["name"], json!(stored_name));
    assert_eq!(
        policy_detail["owner_id"],
        json!(stored_owner.map(|id| id.to_string()))
    );
    assert_eq!(policy_detail["description"], json!(stored_description));
    assert_eq!(policy_detail["owner_name"], json!(owner_name.as_str()));

    let all_policies = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POLICIES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&all_policies), 2);
    assert!(item(&all_policies, beta)["owner_name"].is_null());

    let by_policy_search = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POLICIES}?search={alpha_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_policy_search), 1);
    assert_eq!(item_ids(&by_policy_search), vec![alpha.to_string()]);

    let sorted_policies = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{POLICIES}?sort=name&order=desc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&sorted_policies), 2);
    assert_eq!(
        item_ids(&sorted_policies),
        vec![beta.to_string(), alpha.to_string()]
    );

    // The rule list joins the policy for the label and keeps the structural id.
    let (status, rule_detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}/{rule_three}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "admin rule detail: {rule_detail}");
    assert_eq!(response_keys(&rule_detail), RULE_KEYS.to_vec());
    assert_eq!(rule_detail["policy_id"], json!(beta.to_string()));
    assert_eq!(rule_detail["policy_name"], json!(beta_name.as_str()));
    let (stored_policy_id, stored_local, stored_remote, stored_rule_description) =
        stored_rule(&pool, rule_three).await?;
    assert_eq!(
        rule_detail["policy_id"],
        json!(stored_policy_id.to_string())
    );
    assert_eq!(rule_detail["local_vid"], json!(stored_local));
    assert_eq!(rule_detail["remote_vid"], json!(stored_remote));
    assert_eq!(rule_detail["description"], json!(stored_rule_description));

    let all_rules = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&all_rules), 3);
    assert_eq!(
        item(&all_rules, rule_two)["policy_name"],
        json!(alpha_name.as_str())
    );

    // Search keeps its documented columns: the policy name label, the two VIDs
    // and the description.
    let by_policy_name = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?search={alpha_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_policy_name), 2);
    let by_local = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?search=2222&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_local), 1);
    assert_eq!(item_ids(&by_local), vec![rule_two.to_string()]);
    let by_remote = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?search=3333&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_remote), 1);
    assert_eq!(item_ids(&by_remote), vec![rule_three.to_string()]);

    // Declared filters keep their exact semantics.
    let by_policy_id = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?policy_id={alpha}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_policy_id), 2);
    let by_local_filter = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?local_vid=2222&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(item_ids(&by_local_filter), vec![rule_two.to_string()]);
    let by_remote_filter = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?remote_vid=3333&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(item_ids(&by_remote_filter), vec![rule_three.to_string()]);
    let sorted_rules = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?sort=local_vid&order=desc&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item_ids(&sorted_rules),
        vec![
            rule_three.to_string(),
            rule_two.to_string(),
            rule_one.to_string()
        ]
    );
    let empty_offset = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{RULES}?limit=1&offset=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&empty_offset),
        3,
        "an empty page keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    // A resource-level grant reads both classes. A denied policy is hidden from
    // its own collection while its rule survives with a null label.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-vlantr-read").await?;
    let reader_read = format!("pip368 vlantr read {reader}");
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(reader, &reader_read, &["READ"]),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;
    let reader_rules = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RULES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&reader_rules), 3);
    assert_eq!(
        item(&reader_rules, rule_one)["policy_name"],
        json!(alpha_name.as_str())
    );

    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 vlantr policy beta deny {reader}"),
            "deny",
            "READ",
            &[beta],
        ),
    )
    .await?;
    let masked_rules = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RULES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&masked_rules),
        3,
        "the unreadable policy hides its label, not the rule"
    );
    let masked_rule = item(&masked_rules, rule_three);
    assert_eq!(masked_rule["policy_id"], json!(beta.to_string()));
    assert!(
        masked_rule["policy_name"].is_null(),
        "the policy label needs the policy class read: {masked_rule}"
    );
    let hidden_name_search = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RULES}?search={beta_name}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_name_search),
        0,
        "an unreadable policy name must not be searchable"
    );
    let reader_policies = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POLICIES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&reader_policies), 1);
    assert_eq!(item_ids(&reader_policies), vec![alpha.to_string()]);
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{POLICIES}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden policy reads as missing"
    );

    // A denied rule is hidden from page, total, search and detail.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 vlantr rule one deny {reader}"),
            "deny",
            "READ",
            &[rule_one],
        ),
    )
    .await?;
    let denied_rules = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RULES}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&denied_rules), 2);
    assert!(!item_ids(&denied_rules).contains(&rule_one.to_string()));
    let denied_search = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RULES}?search=alpha%20rule%20one&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&denied_search),
        0,
        "a hidden rule must not match search"
    );
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{RULES}/{rule_one}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden rule reads as missing"
    );

    // An object grant on one policy reads its collection row and leaves the rule
    // class empty: the two classes are independent typed decisions.
    let (object_user, object_username) =
        seed_restricted_user(&pool, "pip368-vlantr-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            object_user,
            &format!("pip368 vlantr policy alpha read {object_user}"),
            "allow",
            "READ",
            &[alpha],
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let object_policies = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{POLICIES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(object_policies.0, StatusCode::OK);
    assert_eq!(total(&object_policies.1), 1);
    assert_eq!(item_ids(&object_policies.1), vec![alpha.to_string()]);
    let object_rules = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{RULES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(
        object_rules.0,
        StatusCode::OK,
        "a grant that matches no rule row is an empty page"
    );
    assert_eq!(total(&object_rules.1), 0);
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{POLICIES}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A read-scoped PAT narrows both classes through the canonical token ceiling.
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 vlantr read token {suffix}"),
            "scopes": [
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{rule_two}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let (status, pat_page) = request_bearer(
        &harness.app,
        &bearer,
        "GET",
        &format!("{RULES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the PAT rule read: {pat_page}");
    assert_eq!(total(&pat_page), 1, "the token ceiling filters the rows");
    assert_eq!(item_ids(&pat_page), vec![rule_two.to_string()]);
    assert_eq!(
        item(&pat_page, rule_two)["policy_id"],
        json!(alpha.to_string())
    );
    assert!(
        item(&pat_page, rule_two)["policy_name"].is_null(),
        "the ceiling also bounds the policy label class"
    );
    let (status, pat_policies) = request_bearer(
        &harness.app,
        &bearer,
        "GET",
        &format!("{POLICIES}?limit=100"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total(&pat_policies), 0);
    let (status, _) = request_bearer(
        &harness.app,
        &bearer,
        "GET",
        &format!("{RULES}/{rule_one}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the token ceiling reads as missing"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_, none_username) = seed_restricted_user(&pool, "pip368-vlantr-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", POLICIES, None).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no policy read grant is refused"
    );
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{POLICIES}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = request(&harness.app, &none_cookie, "GET", RULES, None).await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "no rule read grant is refused"
    );
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{RULES}/{rule_one}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the rule detail read is refused by the same decision"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_translation_writer_authority_references_and_stored_echo() -> TestResult {
    let harness = isolated_app::harness("pip368_vlantr", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let owner_alpha = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("vlantr-own-a-{suffix}"),
    )
    .await?;
    let owner_beta = create_owner(
        &harness.app,
        &harness.cookie,
        &format!("vlantr-own-b-{suffix}"),
    )
    .await?;
    let owner_alpha_name = owner_name_of(&pool, owner_alpha).await?;
    let alpha_name = format!("vlantr-w-alpha-{suffix}");
    let beta_name = format!("vlantr-w-beta-{suffix}");
    let alpha = create_policy(
        &harness.app,
        &harness.cookie,
        &alpha_name,
        Some(owner_alpha),
    )
    .await?;
    let beta = create_policy(&harness.app, &harness.cookie, &beta_name, Some(owner_beta)).await?;
    let existing = create_rule(
        &harness.app,
        &harness.cookie,
        alpha,
        101,
        201,
        "existing rule",
    )
    .await?;
    let delta = create_rule(&harness.app, &harness.cookie, alpha, 102, 202, "delta rule").await?;

    let (writer, writer_username) = seed_restricted_user(&pool, "pip368-vlantr-writer").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            writer,
            &format!("pip368 vlantr create {writer}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 vlantr update {writer}"),
            "allow",
            &["UPDATE"],
            &[existing, delta, alpha],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(
            writer,
            &format!("pip368 vlantr delete {writer}"),
            "allow",
            &["DELETE"],
            &[delta],
        ),
    )
    .await?;
    let policy_read = format!("pip368 vlantr policy read {writer}");
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(writer, &policy_read, "allow", &["READ"], &[alpha]),
    )
    .await?;
    let owner_read = format!("pip368 vlantr owner read {writer}");
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped_actions(writer, &owner_read, "allow", &["READ"], &[owner_alpha]),
    )
    .await?;
    let writer_cookie = login(&harness.app, &writer_username).await?;

    // A create whose parent policy is readable succeeds and its echo resolves the
    // label under the current policy Read.
    let created_description = "created rule";
    let (status, created) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        RULES,
        Some(json!({
            "policy_id": alpha.to_string(),
            "local_vid": 111,
            "remote_vid": 211,
            "description": created_description,
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "authorized create: {created}");
    assert_eq!(response_keys(&created), RULE_KEYS.to_vec());
    assert_eq!(created["policy_name"], json!(alpha_name.as_str()));
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let (stored_policy_id, stored_local, stored_remote, stored_description) =
        stored_rule(&pool, created_id).await?;
    assert_eq!(stored_policy_id, alpha);
    assert_eq!(stored_local, 111);
    assert_eq!(stored_remote, 211);
    assert_eq!(stored_description, created_description);
    assert_eq!(created["policy_id"], json!(stored_policy_id.to_string()));
    assert_eq!(created["local_vid"], json!(stored_local));
    assert_eq!(created["remote_vid"], json!(stored_remote));
    assert_eq!(created["description"], json!(stored_description));

    // An unreadable parent policy refuses the create and stores nothing.
    let denied_description = "denied rule";
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        RULES,
        Some(json!({
            "policy_id": beta.to_string(),
            "local_vid": 112,
            "remote_vid": 212,
            "description": denied_description,
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a create that attaches an unreadable policy is refused"
    );
    assert_eq!(
        rule_row_count(&pool, denied_description).await?,
        0,
        "a refused create writes no candidate row"
    );

    // No rule Create authority is decided before policy existence: an existing
    // policy id and a random missing one produce the same refusal and no row.
    let (_no_creator, no_creator_username) =
        seed_restricted_user(&pool, "pip368-vlantr-nocreate").await?;
    let no_creator_cookie = login(&harness.app, &no_creator_username).await?;
    let existing_policy_description = "no-create existing policy";
    let missing_policy_description = "no-create missing policy";
    let missing_policy = Uuid::now_v7();
    let (existing_status, existing_body) = request(
        &harness.app,
        &no_creator_cookie,
        "POST",
        RULES,
        Some(json!({
            "policy_id": alpha.to_string(),
            "local_vid": 113,
            "remote_vid": 213,
            "description": existing_policy_description,
        })),
    )
    .await?;
    let (missing_status, missing_body) = request(
        &harness.app,
        &no_creator_cookie,
        "POST",
        RULES,
        Some(json!({
            "policy_id": missing_policy.to_string(),
            "local_vid": 114,
            "remote_vid": 214,
            "description": missing_policy_description,
        })),
    )
    .await?;
    assert_eq!(
        existing_status,
        StatusCode::FORBIDDEN,
        "existing policy without rule Create: {existing_body}"
    );
    assert_eq!(
        missing_status,
        StatusCode::FORBIDDEN,
        "missing policy without rule Create: {missing_body}"
    );
    assert_eq!(
        existing_body["code"], missing_body["code"],
        "the refusal must not distinguish policy existence: {existing_body} / {missing_body}"
    );
    assert!(
        existing_body["code"].is_string(),
        "the shared refusal carries a real error code: {existing_body}"
    );
    assert_eq!(rule_row_count(&pool, existing_policy_description).await?, 0);
    assert_eq!(rule_row_count(&pool, missing_policy_description).await?, 0);

    // Update is mutation-only: no rule Read is held, and an unchanged policy
    // needs no new Read.
    let (status, updated) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{RULES}/{existing}"),
        Some(json!({"description": "written without a read"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "mutation-only update: {updated}");
    assert_eq!(updated["policy_name"], json!(alpha_name.as_str()));
    assert_eq!(
        stored_rule(&pool, existing).await?.3,
        "written without a read"
    );

    // A changed reference the caller cannot read is refused before any write.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{RULES}/{existing}"),
        Some(json!({"policy_id": beta.to_string(), "description": "must not persist"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed unreadable policy is refused"
    );
    assert_eq!(stored_rule(&pool, existing).await?.0, alpha);
    assert_eq!(
        stored_rule(&pool, existing).await?.3,
        "written without a read"
    );

    // Resending the same policy needs no policy Read; the current authority only
    // withholds the label, never the structural id or the write.
    set_policy_enabled(&pool, &policy_read, false).await?;
    let (status, resend) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{RULES}/{existing}"),
        Some(json!({
            "policy_id": alpha.to_string(),
            "description": "resend without a read",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged policy needs no new Read: {resend}"
    );
    assert_eq!(resend["policy_id"], json!(alpha.to_string()));
    assert!(
        resend["policy_name"].is_null(),
        "the echo label follows the authority current at commit: {resend}"
    );
    assert_eq!(
        stored_rule(&pool, existing).await?.3,
        "resend without a read"
    );
    assert_eq!(stored_rule(&pool, existing).await?.0, alpha);

    // Delete-only authority is enough to remove the row.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "DELETE",
        &format!("{RULES}/{delta}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "delete-only mutation");
    assert_eq!(rule_row_count(&pool, "delta rule").await?, 0);

    // Policy owner: a create with a readable owner succeeds and the admin-owned
    // label follows the readable row.
    let writer_policy_name = format!("vlantr-w-created-{suffix}");
    let (status, created_policy) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POLICIES,
        Some(json!({
            "name": writer_policy_name,
            "description": "created by the writer",
            "owner_id": owner_alpha.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "owner create: {created_policy}"
    );
    assert_eq!(
        created_policy["owner_name"],
        json!(owner_alpha_name.as_str()),
        "owner_name follows the readable row"
    );
    let writer_policy = Uuid::parse_str(created_policy["id"].as_str().ok_or("policy id")?)?;
    assert_eq!(
        stored_policy(&pool, writer_policy).await?.1,
        Some(owner_alpha)
    );

    // An unreadable owner refuses the create and stores nothing.
    let denied_policy_name = format!("vlantr-w-denied-{suffix}");
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "POST",
        POLICIES,
        Some(json!({
            "name": denied_policy_name,
            "description": "",
            "owner_id": owner_beta.to_string(),
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a create that attaches an unreadable owner is refused"
    );
    assert_eq!(policy_row_count(&pool, &denied_policy_name).await?, 0);

    // A changed owner the caller cannot read is refused before any write.
    let (status, _) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{POLICIES}/{alpha}"),
        Some(json!({"owner_id": owner_beta.to_string()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed unreadable owner is refused"
    );
    assert_eq!(stored_policy(&pool, alpha).await?.1, Some(owner_alpha));

    // Resending the same owner needs no owner Read, and the label still follows
    // the readable row.
    set_policy_enabled(&pool, &owner_read, false).await?;
    let (status, resent_owner) = request(
        &harness.app,
        &writer_cookie,
        "PATCH",
        &format!("{POLICIES}/{alpha}"),
        Some(json!({
            "owner_id": owner_alpha.to_string(),
            "description": "owner resend",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged owner needs no new Read: {resent_owner}"
    );
    assert_eq!(resent_owner["owner_id"], json!(owner_alpha.to_string()));
    assert_eq!(
        resent_owner["owner_name"],
        json!(owner_alpha_name.as_str()),
        "owner_name is never gated by an owner Read"
    );
    let (_, stored_owner_id, stored_writer_description) = stored_policy(&pool, alpha).await?;
    assert_eq!(stored_owner_id, Some(owner_alpha));
    assert_eq!(stored_writer_description, "owner resend");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn vlan_translation_writer_token_scope_is_revalidated_while_waiting() -> TestResult {
    let harness = isolated_app::harness("pip368_vlantr", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let policy_name = format!("vlantr-pat-policy-{suffix}");
    let policy = create_policy(&harness.app, &harness.cookie, &policy_name, None).await?;
    let rule = create_rule(&harness.app, &harness.cookie, policy, 301, 401, "pat rule").await?;
    sqlx::query(
        "UPDATE ipam_vlantranslationrule SET description = 'before the wait' WHERE id = $1",
    )
    .bind(rule)
    .execute(&pool)
    .await?;

    // The token may Update the rule and Read its policy label, exactly the two
    // decisions one PATCH needs.
    let (status, token_body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(json!({
            "name": format!("pip368 vlantr token {suffix}"),
            "scopes": [
                {"action": "update", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{rule}")},
                {"action": "read", "resource_type": "inventory",
                 "resource_pattern": format!("inventory:{policy}")},
            ],
        })),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token create: {token_body}");
    let bearer = token_body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned();
    let token_id = Uuid::parse_str(bearer.split('_').nth(1).ok_or("token id")?)?;

    // Ground the pre-wait state: the same caller sees the policy label.
    let (status, before) = request_bearer(
        &harness.app,
        &bearer,
        "PATCH",
        &format!("{RULES}/{rule}"),
        Some(json!({"description": "before the wait"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "pre-wait update: {before}");
    assert_eq!(before["policy_name"], json!(policy_name.as_str()));
    assert_eq!(before["description"], json!("before the wait"));
    let (stored_policy_before, _, _, stored_description_before) = stored_rule(&pool, rule).await?;
    assert_eq!(stored_policy_before, policy);
    assert_eq!(stored_description_before, "before the wait");

    // Park the writer on the owning lock, then drop the token's Update scope.
    let mut holder = pool.begin().await?;
    let holder_pid = hold_hardware_graph(&mut holder).await?;
    let body = json!({"description": "must not persist"}).to_string();
    let pending = Request::builder()
        .method("PATCH")
        .uri(format!("{RULES}/{rule}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {bearer}"))
        .body(Body::from(body))?;
    let app: Router = harness.app.clone();
    let waiting_writer = tokio::spawn(async move { app.oneshot(pending).await });
    await_waiting_on(&pool, holder_pid).await?;
    let narrowed = sqlx::query(
        "DELETE FROM auth_user_api_token_scope WHERE token_id = $1 AND action = 'UPDATE'",
    )
    .bind(token_id)
    .execute(&mut *holder)
    .await?
    .rows_affected();
    assert_eq!(
        narrowed, 1,
        "the update scope is removed while the token waits"
    );
    holder.commit().await?;

    let response = match tokio::time::timeout(Duration::from_secs(20), waiting_writer).await?? {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| Box::<dyn std::error::Error + Send + Sync>::from(error.to_string()))?;
    let denial: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an active token that lost Update is denied by the adapter: {denial}"
    );
    assert_eq!(
        denial["code"],
        json!("TOKEN_SCOPE_DENIED"),
        "the canonical scope denial, not a token lifecycle error: {denial}"
    );
    let (stored_policy_after, _, _, stored_description_after) = stored_rule(&pool, rule).await?;
    assert_eq!(stored_policy_after, policy);
    assert_eq!(
        stored_description_after, "before the wait",
        "a denied write stores nothing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
