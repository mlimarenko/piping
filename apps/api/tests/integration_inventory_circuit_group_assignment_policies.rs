//! PIP-368: circuit-group-assignment reads are scoped by the caller's typed
//! Inventory row predicate, and each hydrated label — the owning circuit group
//! and the physical or virtual circuit member — by the referenced class's own
//! predicate. A hidden reference keeps its structural id and the assignment row
//! while contributing no label, and the free-text search cannot match a label the
//! caller may not read.
//!
//! The route mount is `/api/v1/inventory/circuit-group-assignments`.
//! `circuits.circuitgroupassignment` is a registered coarse public type: the
//! classifier derives its row across the object-reference registry with no
//! attribute keys, so the typed `object_type` fixtures below are seeded directly
//! and labelled — that shape is not publicly authorable and the matrix is
//! unchanged. Mutation and response-label decisions run on the writer's locked
//! transaction, with independent Read authority for each hydrated reference.
//!
//! The read fixtures are real `circuits_circuit`, `circuits_virtualcircuit` and
//! `circuits_circuitgroup` rows behind the tagged member and the group FK; the
//! read fixtures store assignments directly to isolate read authority from the
//! separately exercised writer boundary.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use piping_inventory_domain::custom_fields::domain::{
    CustomFieldType, FilterLogic, NewCustomFieldDefinition, UiEditable, UiVisible,
};
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const ASSIGNMENTS: &str = "/api/v1/inventory/circuit-group-assignments";
const ASSIGNMENT_TOKEN: &str = "circuits.circuitgroupassignment";

#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_write_echo_rechecks_reference_read_after_lock_wait() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_echo", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;
    let group_name = format!("group-visible-{}", fixtures.suffix);

    for (assignment, member, member_type, revoke_group) in [
        (
            fixtures.assignment_a,
            fixtures.circuit_visible,
            "circuits.circuit",
            true,
        ),
        (
            fixtures.assignment_c,
            fixtures.virtual_circuit,
            "circuits.virtualcircuit",
            false,
        ),
    ] {
        let (writer, username) = seed_restricted_user(&pool, "pip368-cga-echo").await?;
        let group_policy = format!("pip368 cga echo group {writer}");
        let member_policy = format!("pip368 cga echo member {writer}");
        for (name, action, id) in [
            (
                format!("pip368 cga echo update {writer}"),
                "UPDATE",
                assignment,
            ),
            (group_policy.clone(), "READ", fixtures.group_visible),
            (member_policy.clone(), "READ", member),
        ] {
            publish_policy(
                &harness.app,
                &harness.cookie,
                inventory_scoped(writer, &name, "allow", action, id),
            )
            .await?;
        }
        let cookie = login(&harness.app, &username).await?;
        let path = format!("{ASSIGNMENTS}/{assignment}");
        let member_label: String = sqlx::query_scalar(match member_type {
            "circuits.circuit" => "SELECT cid FROM circuits_circuit WHERE id = $1",
            _ => "SELECT cid FROM circuits_virtualcircuit WHERE id = $1",
        })
        .bind(member)
        .fetch_one(&pool)
        .await?;
        let (status, before) = request(
            &harness.app,
            &cookie,
            "PATCH",
            &path,
            Some(json!({"priority": "primary"})),
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "mutation-only update: {before}");
        assert_eq!(before["group_name"], json!(group_name));
        assert_eq!(
            before["member"],
            json!({
                "object_type": member_type,
                "object_id": member.to_string(),
                "label": member_label,
            })
        );
        let stored_before: (Uuid, Uuid, Vec<String>, Value) = sqlx::query_as(
            "SELECT group_id, member_id, tags, custom_field_data \
             FROM circuits_circuitgroupassignment WHERE id = $1",
        )
        .bind(assignment)
        .fetch_one(&pool)
        .await?;

        let mut holder = pool.begin().await?;
        sqlx::query("SELECT dcim_acquire_hardware_graph()")
            .execute(&mut *holder)
            .await?;
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *holder)
            .await?;
        let app = harness.app.clone();
        let pending_cookie = cookie.clone();
        let pending_path = path.clone();
        let pending = tokio::spawn(async move {
            request(
                &app,
                &pending_cookie,
                "PATCH",
                &pending_path,
                Some(json!({"priority": "secondary"})),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks l \
                     WHERE l.locktype = 'advisory' AND NOT l.granted \
                       AND $1 = ANY(pg_blocking_pids(l.pid)))",
                )
                .bind(holder_pid)
                .fetch_one(&pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        let revoked = sqlx::query("UPDATE rbac_policy SET enabled = false WHERE name = $1")
            .bind(if revoke_group {
                &group_policy
            } else {
                &member_policy
            })
            .execute(&mut *holder)
            .await?
            .rows_affected();
        assert_eq!(revoked, 1, "only the reference Read is revoked");
        bump_policy_cache().await?;
        holder.commit().await?;
        let result = tokio::time::timeout(Duration::from_secs(20), pending).await??;
        let (status, echo) = result?;
        assert_eq!(status, StatusCode::OK, "unchanged reference: {echo}");
        assert_eq!(echo["group_id"], json!(fixtures.group_visible.to_string()));
        assert_eq!(echo["member"]["object_type"], json!(member_type));
        assert_eq!(echo["member"]["object_id"], json!(member.to_string()));
        assert_eq!(echo["priority"], json!("secondary"));
        if revoke_group {
            assert!(echo["group_name"].is_null(), "revoked group label: {echo}");
            assert_eq!(echo["member"]["label"], json!(member_label));
        } else {
            assert_eq!(echo["group_name"], json!(group_name));
            assert!(
                echo["member"]["label"].is_null(),
                "revoked member label: {echo}"
            );
        }
        let stored_after: (Uuid, Uuid, Vec<String>, Value) = sqlx::query_as(
            "SELECT group_id, member_id, tags, custom_field_data \
             FROM circuits_circuitgroupassignment WHERE id = $1",
        )
        .bind(assignment)
        .fetch_one(&pool)
        .await?;
        assert_eq!(stored_after, stored_before);
        let priority: Option<String> = sqlx::query_scalar(
            "SELECT priority FROM circuits_circuitgroupassignment WHERE id = $1",
        )
        .bind(assignment)
        .fetch_one(&pool)
        .await?;
        assert_eq!(priority.as_deref(), Some("secondary"));
    }

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The exact response surface: the stored assignment row, the two reference
/// labels and the masked custom-field document.
const ASSIGNMENT_KEYS: [&str; 11] = [
    "created",
    "custom_fields",
    "external_id",
    "group_id",
    "group_name",
    "id",
    "last_updated",
    "member",
    "piping_synced_at",
    "priority",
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

async fn create_policy(app: &Router, admin: &str, body: &Value) -> TestResult<StatusCode> {
    let payload = body.to_string();
    let (status, _) = common::request_with_auth(
        app,
        "POST",
        "/api/v1/admin/access-control/policies",
        Some(payload.as_str()),
        Some(admin),
        None,
    )
    .await?;
    Ok(status)
}

async fn publish_policy(app: &Router, admin: &str, body: Value) -> TestResult<()> {
    let status = create_policy(app, admin, &body).await?;
    if !status.is_success() {
        return Err(format!("policy create answered {status}").into());
    }
    Ok(())
}

/// The resource-level Inventory grant: no typed constraint.
fn inventory_allow(user: Uuid, name: &str, actions: &[&str]) -> Value {
    json!({
        "name": name,
        "effect": "allow",
        "actions": actions,
        "resource_types": ["inventory"],
        "resources": ["*"],
        "subjects": [format!("user:{user}")],
        "enabled": true
    })
}

/// An object-scoped allow/deny on one `inventory:<id>`.
fn inventory_scoped(user: Uuid, name: &str, effect: &str, action: &str, resource: Uuid) -> Value {
    json!({
        "name": name,
        "effect": effect,
        "actions": [action],
        "resource_types": ["inventory"],
        "resources": [format!("inventory:{resource}")],
        "subjects": [format!("user:{user}")],
        "enabled": true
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

/// A typed policy seeded directly. This class is derived coarse, so the public
/// writer rejects an `object_type`-discriminated policy for it; the fixture is
/// labelled for that reason and the cache is bumped.
async fn typed_policy(
    pool: &sqlx::PgPool,
    user: Uuid,
    name: &str,
    effect: &str,
    action: &str,
    token: &str,
) -> TestResult {
    sqlx::query(
        "INSERT INTO rbac_policy (id, name, effect, actions, resource_types, constraints, \
         subjects, resources, enabled) \
         VALUES ($1, $2, $3, $4, '[\"INVENTORY\"]'::jsonb, $5, $6, '[]'::jsonb, true)",
    )
    .bind(Uuid::now_v7())
    .bind(name)
    .bind(effect)
    .bind(json!([action]))
    .bind(json!({"attributes": {"object_type": token}}))
    .bind(json!([format!("user:{user}")]))
    .execute(pool)
    .await?;
    bump_policy_cache().await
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

struct Fixtures {
    group_visible: Uuid,
    group_hidden: Uuid,
    circuit_visible: Uuid,
    circuit_hidden: Uuid,
    virtual_circuit: Uuid,
    assignment_a: Uuid,
    assignment_b: Uuid,
    assignment_c: Uuid,
    suffix: String,
}

/// Two real circuit groups, two real physical circuits and one real virtual
/// circuit, joined by three stored assignments: `a` (visible group + visible
/// circuit), `b` (hidden group + hidden circuit) and `c` (visible group +
/// virtual circuit).
async fn fixtures(pool: &sqlx::PgPool) -> TestResult<Fixtures> {
    let suffix = unique_suffix();
    let provider = Uuid::now_v7();
    let circuit_type = Uuid::now_v7();
    let virtual_type = Uuid::now_v7();
    let network = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_provider \
         (id,name,slug,description,comments,custom_field_data) \
         VALUES ($1,$2,$3,'','','{}')",
    )
    .bind(provider)
    .bind(format!("PIP368 Provider {suffix}"))
    .bind(format!("pip368-provider-{suffix}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO circuits_circuittype \
         (id,name,slug,color,description,comments,custom_field_data) \
         VALUES ($1,$2,$3,'155dfc','','','{}')",
    )
    .bind(circuit_type)
    .bind(format!("Physical {suffix}"))
    .bind(format!("physical-{suffix}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO circuits_virtualcircuittype \
         (id,name,slug,color,description,comments,custom_field_data) \
         VALUES ($1,$2,$3,'155dfc','','','{}')",
    )
    .bind(virtual_type)
    .bind(format!("Virtual {suffix}"))
    .bind(format!("virtual-{suffix}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO circuits_providernetwork \
         (id,provider_id,name,service_id,description,comments,custom_field_data) \
         VALUES ($1,$2,$3,'','','','{}')",
    )
    .bind(network)
    .bind(provider)
    .bind(format!("Network {suffix}"))
    .execute(pool)
    .await?;

    let circuit_visible = Uuid::now_v7();
    let circuit_hidden = Uuid::now_v7();
    for (id, cid) in [
        (circuit_visible, format!("visible-circuit-{suffix}")),
        (circuit_hidden, format!("hidden-circuit-{suffix}")),
    ] {
        sqlx::query(
            "INSERT INTO circuits_circuit \
             (id,provider_id,type_id,cid,status,description,comments,custom_field_data) \
             VALUES ($1,$2,$3,$4,'active','','','{}')",
        )
        .bind(id)
        .bind(provider)
        .bind(circuit_type)
        .bind(cid)
        .execute(pool)
        .await?;
    }
    let virtual_circuit = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_virtualcircuit \
         (id,provider_network_id,type_id,cid,status,description,comments,custom_field_data) \
         VALUES ($1,$2,$3,$4,'active','','','{}')",
    )
    .bind(virtual_circuit)
    .bind(network)
    .bind(virtual_type)
    .bind(format!("visible-virtual-{suffix}"))
    .execute(pool)
    .await?;

    let group_visible = Uuid::now_v7();
    let group_hidden = Uuid::now_v7();
    for (id, name) in [
        (group_visible, format!("group-visible-{suffix}")),
        (group_hidden, format!("hidden-group-{suffix}")),
    ] {
        sqlx::query(
            "INSERT INTO circuits_circuitgroup \
             (id,name,slug,description,comments,custom_field_data) \
             VALUES ($1,$2,$3,'','','{}')",
        )
        .bind(id)
        .bind(name)
        .bind(id.to_string())
        .execute(pool)
        .await?;
    }

    let assignment_a = seed_assignment(
        pool,
        group_visible,
        "circuits.circuit",
        circuit_visible,
        "primary",
    )
    .await?;
    let assignment_b = seed_assignment(
        pool,
        group_hidden,
        "circuits.circuit",
        circuit_hidden,
        "secondary",
    )
    .await?;
    let assignment_c = seed_assignment(
        pool,
        group_visible,
        "circuits.virtualcircuit",
        virtual_circuit,
        "tertiary",
    )
    .await?;

    Ok(Fixtures {
        group_visible,
        group_hidden,
        circuit_visible,
        circuit_hidden,
        virtual_circuit,
        assignment_a,
        assignment_b,
        assignment_c,
        suffix,
    })
}

async fn seed_assignment(
    pool: &sqlx::PgPool,
    group: Uuid,
    member_type: &str,
    member: Uuid,
    priority: &str,
) -> TestResult<Uuid> {
    let (app_label, model) = member_type.split_once('.').ok_or("member type token")?;
    let member_type_id: Uuid =
        sqlx::query_scalar("SELECT id FROM inventory_content_type WHERE app_label=$1 AND model=$2")
            .bind(app_label)
            .bind(model)
            .fetch_one(pool)
            .await?;
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuitgroupassignment \
         (id, custom_field_data, priority, member_id, group_id, member_type_id, tags, \
          created, last_updated) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, ARRAY[]::text[], now(), now())",
    )
    .bind(id)
    .bind(priority)
    .bind(member)
    .bind(group)
    .bind(member_type_id)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real custom-field definition scoped to the assignment content type, created
/// through the production definition service.
async fn create_assignment_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type \
         WHERE app_label = 'circuits' AND model = 'circuitgroupassignment'",
    )
    .fetch_one(&pool)
    .await?;
    harness
        .state
        .services
        .custom_field_definitions
        .create(NewCustomFieldDefinition {
            name: field.to_owned(),
            label: field.to_owned(),
            field_type: CustomFieldType::Text,
            description: String::new(),
            group_name: String::new(),
            required: false,
            enforce_unique: false,
            is_secret,
            default_value: None,
            weight: 100,
            validation_minimum: None,
            validation_maximum: None,
            validation_regex: String::new(),
            validation_schema: None,
            choice_set_id: None,
            related_object_type_id: None,
            related_object_filter: None,
            ui_visible: UiVisible::Always,
            ui_editable: UiEditable::Yes,
            is_cloneable: false,
            search_weight: 1000,
            filter_logic: FilterLogic::Loose,
            object_types: vec![content_type_id],
            applicability: Default::default(),
        })
        .await?;
    Ok(())
}

/// Bind a managed secret to a stored assignment through the canonical
/// custom-field writer and secrets owner — the same port the REST writers use.
async fn bind_assignment_secret(
    state: &piping_backend::app::AppState,
    id: Uuid,
    field_name: &str,
) -> TestResult {
    let mut incoming = serde_json::Map::new();
    incoming.insert(field_name.to_string(), json!("assignment-secret-cleartext"));
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token(ASSIGNMENT_TOKEN, &incoming, Default::default())
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(id, outcome.secret_intents)
        .await?;
    Ok(())
}

/// The collection and detail reads follow the caller's typed row predicate: a
/// real object-scoped `inventory:<id>` READ allow without any resource-level read
/// reads exactly that assignment, a broad read minus an object-scoped row `deny`
/// keeps the same filtered candidate set for page, total, search, the existing
/// filters and sort, and an empty page past the visible end keeps that total.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_read_scope_object_allow_and_coarse_row_deny() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_scope", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;

    // The true public single-object grant: READ on `inventory:<one id>` with no
    // resource-level read at all.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-cga-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            object_user,
            &format!("pip368 assignment object read {object_user}"),
            "allow",
            "READ",
            fixtures.assignment_a,
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read grant reads its object: {single}"
    );
    assert_eq!(single["id"], json!(fixtures.assignment_a.to_string()));
    assert_eq!(
        response_keys(&single),
        ASSIGNMENT_KEYS.to_vec(),
        "the detail is exactly the assignment DTO: {single}"
    );
    let object_page = request(&harness.app, &object_cookie, "GET", ASSIGNMENTS, None).await?;
    assert_eq!(
        object_page.0,
        StatusCode::OK,
        "the scoped collection read is answered, not vetoed"
    );
    assert_eq!(
        total(&object_page.1),
        1,
        "an object-scoped grant renders exactly its object"
    );
    assert_eq!(
        item_ids(&object_page.1),
        vec![fixtures.assignment_a.to_string()]
    );
    for other in [fixtures.assignment_b, fixtures.assignment_c] {
        let (status, _) = request(
            &harness.app,
            &object_cookie,
            "GET",
            &format!("{ASSIGNMENTS}/{other}"),
            None,
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "an object outside the grant reads as missing"
        );
    }

    // A broad read keeps the class while an object-scoped READ deny hides its own
    // row, on every read of the same candidate set.
    let (user, username) = seed_restricted_user(&pool, "pip368-cga-rowdeny").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(user, &format!("pip368 assignment read {user}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment row deny {user}"),
            "deny",
            "READ",
            fixtures.assignment_b,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let page = request(&harness.app, &cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        total(&page),
        2,
        "every stored assignment except the deny row"
    );
    let mut visible = item_ids(&page);
    visible.sort();
    let mut expected = vec![
        fixtures.assignment_a.to_string(),
        fixtures.assignment_c.to_string(),
    ];
    expected.sort();
    assert_eq!(visible, expected);
    let row = item(&page, fixtures.assignment_a);
    assert_eq!(
        response_keys(&row),
        ASSIGNMENT_KEYS.to_vec(),
        "the list row is exactly the assignment DTO: {row}"
    );
    assert!(row["custom_fields"].is_object());
    assert_eq!(
        item(&page, fixtures.assignment_c)["member"]["object_id"],
        json!(fixtures.virtual_circuit.to_string()),
        "the virtual member keeps its structural id"
    );

    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_b),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );

    // The existing filters and sort apply to the visible set only.
    let filtered = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?member_type=circuits.virtualcircuit"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&filtered), 1);
    assert_eq!(item_ids(&filtered), vec![fixtures.assignment_c.to_string()]);

    let by_group = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?group_id={}", fixtures.group_hidden),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&by_group),
        0,
        "a filter naming the hidden row's group finds nothing"
    );

    let by_priority = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?priority=secondary"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&by_priority),
        0,
        "the hidden row's priority finds nothing"
    );

    let by_member = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?member_id={}", fixtures.circuit_visible),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&by_member), 1);
    assert_eq!(
        item_ids(&by_member),
        vec![fixtures.assignment_a.to_string()]
    );

    let sorted = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?sort=member_type&order=asc"),
        None,
    )
    .await?
    .1;
    let member_types: Vec<String> = sorted["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["member"]["object_type"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(
        member_types,
        vec![
            "circuits.circuit".to_string(),
            "circuits.virtualcircuit".to_string()
        ],
        "the existing sort orders the visible set: {sorted}"
    );

    // The hidden row's labels are not searchable: the search runs over the
    // visible candidates only.
    let searched = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?search={}", fixtures.suffix),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&searched),
        2,
        "the search sees the visible candidates, including their labels"
    );

    let empty_offset = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?limit=1&offset=50"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&empty_offset),
        2,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The group and member labels are separate reads: an assignment-class grant
/// renders the rows with no label, a class grant for the member restores that
/// member's own name, a class grant for the group restores the group name, and an
/// object-scoped deny hides one member label again. The structural ids always
/// stay, and the search cannot match a label the caller may not read.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_labels_follow_their_own_grants() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_labels", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;

    let (user, username) = seed_restricted_user(&pool, "pip368-cga-labels").await?;
    typed_policy(
        &pool,
        user,
        &format!("pip368 assignment class read {user}"),
        "allow",
        "READ",
        ASSIGNMENT_TOKEN,
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let hidden = request(&harness.app, &cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        total(&hidden),
        3,
        "the assignment class grant reveals every assignment row"
    );
    for id in [
        fixtures.assignment_a,
        fixtures.assignment_b,
        fixtures.assignment_c,
    ] {
        let row = item(&hidden, id);
        assert_eq!(row["id"], json!(id.to_string()));
        assert!(
            row["group_name"].is_null(),
            "a group the caller cannot read renders no label: {row}"
        );
        assert!(
            row["member"]["label"].is_null(),
            "a member the caller cannot read renders no label: {row}"
        );
        assert!(
            !row["group_id"].is_null() && !row["member"]["object_id"].is_null(),
            "the structural ids stay visible: {row}"
        );
    }
    let (status, detail) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(detail["group_name"].is_null());
    assert!(detail["member"]["label"].is_null());

    // A raw joined-name search would disclose these references; the projected
    // search must not.
    for leaked in [
        format!("group-visible-{}", fixtures.suffix),
        format!("visible-circuit-{}", fixtures.suffix),
        format!("visible-virtual-{}", fixtures.suffix),
    ] {
        let searched = request(
            &harness.app,
            &cookie,
            "GET",
            &format!("{ASSIGNMENTS}?search={leaked}"),
            None,
        )
        .await?
        .1;
        assert_eq!(
            total(&searched),
            0,
            "a hidden reference name must not be searchable: {leaked}"
        );
    }
    let sorted_hidden = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?sort=group_id&order=desc"),
        None,
    )
    .await?;
    assert_eq!(
        sorted_hidden.0,
        StatusCode::OK,
        "ordering over a hidden label stays an answer"
    );
    assert_eq!(total(&sorted_hidden.1), 3);

    // The physical-circuit class grant restores the physical member labels only.
    typed_policy(
        &pool,
        user,
        &format!("pip368 circuit class read {user}"),
        "allow",
        "READ",
        "circuits.circuit",
    )
    .await?;
    let circuit_labels = request(&harness.app, &cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        item(&circuit_labels, fixtures.assignment_a)["member"]["label"],
        json!(format!("visible-circuit-{}", fixtures.suffix))
    );
    assert_eq!(
        item(&circuit_labels, fixtures.assignment_b)["member"]["label"],
        json!(format!("hidden-circuit-{}", fixtures.suffix))
    );
    assert!(
        item(&circuit_labels, fixtures.assignment_c)["member"]["label"].is_null(),
        "the virtual member label is decided by its own class"
    );
    assert!(
        item(&circuit_labels, fixtures.assignment_a)["group_name"].is_null(),
        "the group label is decided by its own class"
    );

    // An object-scoped deny on one circuit hides only that member label.
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit row deny {user}"),
            "deny",
            "READ",
            fixtures.circuit_hidden,
        ),
    )
    .await?;
    let denied_member = request(&harness.app, &cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        item(&denied_member, fixtures.assignment_a)["member"]["label"],
        json!(format!("visible-circuit-{}", fixtures.suffix))
    );
    assert!(
        item(&denied_member, fixtures.assignment_b)["member"]["label"].is_null(),
        "the denied circuit contributes no label"
    );
    let search_visible = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?search=visible-circuit-{}", fixtures.suffix),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item_ids(&search_visible),
        vec![fixtures.assignment_a.to_string()],
        "a readable member name is searchable"
    );
    let search_denied = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{ASSIGNMENTS}?search=hidden-circuit-{}", fixtures.suffix),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&search_denied),
        0,
        "the denied member name must not be searchable"
    );

    // The group class grant restores the group names.
    typed_policy(
        &pool,
        user,
        &format!("pip368 circuit group class read {user}"),
        "allow",
        "READ",
        "circuits.circuitgroup",
    )
    .await?;
    let group_labels = request(&harness.app, &cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        item(&group_labels, fixtures.assignment_a)["group_name"],
        json!(format!("group-visible-{}", fixtures.suffix))
    );
    assert_eq!(
        item(&group_labels, fixtures.assignment_b)["group_name"],
        json!(format!("hidden-group-{}", fixtures.suffix))
    );
    assert_eq!(
        item(&group_labels, fixtures.assignment_a)["group_id"],
        json!(fixtures.group_visible.to_string())
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// No applicable grant is refused instead of answered as an empty page, the
/// typed assignment-class fixture is not publicly authorable, and another class's
/// grant admits no assignment row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_read_requires_its_own_grant() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_grants", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;

    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-cga-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", ASSIGNMENTS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the detail read is refused by the same decision"
    );

    // The public writer refuses a typed `circuits.circuitgroupassignment` policy:
    // the class is derived coarse, so the typed fixtures above are seeded.
    let (refused_user, _) = seed_restricted_user(&pool, "pip368-cga-author").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 assignment typed authoring {refused_user}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": ASSIGNMENT_TOKEN}},
            "subjects": [format!("user:{refused_user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated circuits.circuitgroupassignment policy is not publicly \
         authorable: {refused}"
    );

    // The class fixture reveals exactly the class.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-cga-class").await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 assignment class read {class_user}"),
        "allow",
        "READ",
        ASSIGNMENT_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = request(&harness.app, &class_cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        total(&class_page),
        3,
        "a class-scoped read grant reveals the whole class"
    );
    let (status, _) = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK);

    // Another class's typed read grant admits no assignment.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-cga-other").await?;
    typed_policy(
        &pool,
        other_user,
        &format!("pip368 assignment other class read {other_user}"),
        "allow",
        "READ",
        "circuits.circuittype",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = request(&harness.app, &other_cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no assignment"
    );
    let (status, _) = request(
        &harness.app,
        &other_cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a grant that matches no row reads as missing"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The assignment DTO exposes `custom_fields`, so the read applies the canonical
/// masked view: a declared non-secret value is returned and a bound managed
/// secret is never returned raw, on the detail and on the batched list, while the
/// stored JSONB column stays untouched.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_read_masks_stored_custom_fields() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;
    let suffix = unique_suffix();
    let secret_field = format!("cga_secret_{suffix}");
    let note_field = format!("cga_note_{suffix}");
    create_assignment_field(&harness, &secret_field, true).await?;
    create_assignment_field(&harness, &note_field, false).await?;

    sqlx::query("UPDATE circuits_circuitgroupassignment SET custom_field_data = $2 WHERE id = $1")
        .bind(fixtures.assignment_a)
        .bind(json!({note_field.clone(): "stored-note"}))
        .execute(&pool)
        .await?;
    bind_assignment_secret(&harness.state, fixtures.assignment_a, &secret_field).await?;
    let stored: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM circuits_circuitgroupassignment WHERE id = $1",
    )
    .bind(fixtures.assignment_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored[&note_field], json!("stored-note"));
    assert!(
        !stored.to_string().contains("assignment-secret-cleartext"),
        "the secret cleartext never enters the JSONB column"
    );

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the masked detail read");
    assert_eq!(
        detail["custom_fields"][&secret_field],
        json!("****"),
        "the detail read masks the bound secret"
    );
    assert_eq!(detail["custom_fields"][&note_field], json!("stored-note"));

    let page = request(&harness.app, &harness.cookie, "GET", ASSIGNMENTS, None)
        .await?
        .1;
    let row = item(&page, fixtures.assignment_a);
    assert_eq!(
        row["custom_fields"][&secret_field],
        json!("****"),
        "the batched list read masks the bound secret"
    );
    assert_eq!(row["custom_fields"][&note_field], json!("stored-note"));
    assert!(
        !page.to_string().contains("assignment-secret-cleartext"),
        "no read of the collection returns the secret cleartext"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A real `inventory_tag` row created through the public route, so the tag
/// membership authority and catalogue lock run on real stored identities.
async fn create_tag(app: &Router, cookie: &str, suffix: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        "/api/v1/inventory/tags",
        Some(json!({
            "name": format!("Assignment tag {suffix}"),
            "slug": format!("assignment-tag-{suffix}"),
            "color": "155dfc",
            "weight": 0
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("tag create answered {status}: {body}").into());
    }
    Uuid::parse_str(body["id"].as_str().ok_or("tag id")?).map_err(Into::into)
}

fn assignment_payload(group: Uuid, member: Uuid, kind: &str) -> Value {
    json!({"group_id":group,"member":{"object_type":kind,"object_id":member},"priority":"primary"})
}

/// Create is decided on the candidate row and on both required references inside
/// the writer's transaction: an ordinary coarse create echoes the stored row with
/// its readable labels, a caller without a group read is refused, a caller without
/// a member read is refused, an explicit object-scoped deny on either reference is
/// refused, a seeded typed child fixture creates, and a missing or wrongly typed
/// reference is a refused payload while a duplicate stays a conflict.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_create_decides_child_and_references() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_create", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;
    let suffix = fixtures.suffix.clone();

    // Ordinary coarse create: the full reader echoes the stored row with both
    // readable labels.
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        ASSIGNMENTS,
        Some(assignment_payload(
            fixtures.group_hidden,
            fixtures.virtual_circuit,
            "circuits.virtualcircuit",
        )),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "the coarse create: {created}");
    assert_eq!(
        response_keys(&created),
        ASSIGNMENT_KEYS.to_vec(),
        "the create echo is exactly the assignment DTO: {created}"
    );
    assert_eq!(
        created["group_name"],
        json!(format!("hidden-group-{suffix}")),
        "the readable group label is echoed"
    );
    assert_eq!(
        created["member"]["label"],
        json!(format!("visible-virtual-{suffix}")),
        "the readable member label is echoed"
    );

    // A caller that may create but cannot read the group is refused, and nothing
    // is stored; the same caller still cannot create until the member is readable.
    let (user, username) = seed_restricted_user(&pool, "pip368-cga-create").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            user,
            &format!("pip368 assignment create {user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;
    let body = assignment_payload(
        fixtures.group_visible,
        fixtures.circuit_hidden,
        "circuits.circuit",
    );
    let (status, _) = request(
        &harness.app,
        &cookie,
        "POST",
        ASSIGNMENTS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable group reference refuses the create"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment create group read {user}"),
            "allow",
            "READ",
            fixtures.group_visible,
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &cookie,
        "POST",
        ASSIGNMENTS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable member reference still refuses the create"
    );
    let stored_before: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM circuits_circuitgroupassignment WHERE group_id = $1 AND member_id = $2",
    )
    .bind(fixtures.group_visible)
    .bind(fixtures.circuit_hidden)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_before, 0,
        "a refused reference persists no assignment"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment create member read {user}"),
            "allow",
            "READ",
            fixtures.circuit_hidden,
        ),
    )
    .await?;
    let (status, created) = request(
        &harness.app,
        &cookie,
        "POST",
        ASSIGNMENTS,
        Some(body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "readable references allow the create: {created}"
    );
    assert_eq!(
        created["group_id"],
        json!(fixtures.group_visible.to_string())
    );
    assert_eq!(
        created["member"]["object_id"],
        json!(fixtures.circuit_hidden.to_string())
    );

    // An explicit object-scoped deny on one reference wins over a class read.
    // This attempt also proves the refused combo stores nothing, so the same free
    // combo can be used by the allow stage below.
    let (deny_user, deny_username) = seed_restricted_user(&pool, "pip368-cga-create-deny").await?;
    for (action, token) in [
        ("CREATE", ASSIGNMENT_TOKEN),
        ("READ", "circuits.circuitgroup"),
        ("READ", "circuits.circuit"),
    ] {
        typed_policy(
            &pool,
            deny_user,
            &format!("pip368 assignment deny stage {action} {token} {deny_user}"),
            "allow",
            action,
            token,
        )
        .await?;
    }
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            deny_user,
            &format!("pip368 assignment group reference deny {deny_user}"),
            "deny",
            "READ",
            fixtures.group_hidden,
        ),
    )
    .await?;
    let deny_cookie = login(&harness.app, &deny_username).await?;
    let denied_body = assignment_payload(
        fixtures.group_hidden,
        fixtures.circuit_visible,
        "circuits.circuit",
    );
    let (status, _) = request(
        &harness.app,
        &deny_cookie,
        "POST",
        ASSIGNMENTS,
        Some(denied_body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an object-scoped deny on the referenced group refuses the create"
    );
    let stored_denied: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM circuits_circuitgroupassignment WHERE group_id = $1 AND member_id = $2",
    )
    .bind(fixtures.group_hidden)
    .bind(fixtures.circuit_visible)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        stored_denied, 0,
        "the denied reference stored no assignment"
    );

    // The directly seeded typed class fixtures are not publicly authorable; they
    // still authorize the child create and both reference reads.
    let (typed_user, typed_username) =
        seed_restricted_user(&pool, "pip368-cga-create-typed").await?;
    for (action, token) in [
        ("CREATE", ASSIGNMENT_TOKEN),
        ("READ", "circuits.circuitgroup"),
        ("READ", "circuits.circuit"),
    ] {
        typed_policy(
            &pool,
            typed_user,
            &format!("pip368 assignment {action} {token} {typed_user}"),
            "allow",
            action,
            token,
        )
        .await?;
    }
    let typed_cookie = login(&harness.app, &typed_username).await?;
    let typed_body = denied_body;
    let (status, typed_created) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        ASSIGNMENTS,
        Some(typed_body.clone()),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the typed child create is decided on the writer connection: {typed_created}"
    );
    assert_eq!(
        typed_created["group_name"],
        json!(format!("hidden-group-{suffix}")),
        "the typed group read renders the label"
    );

    // Refused payloads: a missing group, a missing member, and a member kind this
    // relation does not accept.
    for body in [
        assignment_payload(Uuid::now_v7(), fixtures.circuit_visible, "circuits.circuit"),
        assignment_payload(fixtures.group_visible, Uuid::now_v7(), "circuits.circuit"),
        assignment_payload(
            fixtures.group_visible,
            fixtures.circuit_visible,
            "dcim.device",
        ),
    ] {
        let (status, _) = request(
            &harness.app,
            &harness.cookie,
            "POST",
            ASSIGNMENTS,
            Some(body),
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a missing or wrongly typed reference is a refused payload"
        );
    }

    // The unique membership stays a conflict and stores no second row.
    let (status, _) = request(
        &harness.app,
        &typed_cookie,
        "POST",
        ASSIGNMENTS,
        Some(typed_body),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate membership stays a conflict"
    );
    let duplicates: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM circuits_circuitgroupassignment WHERE group_id = $1 AND member_id = $2",
    )
    .bind(fixtures.group_hidden)
    .bind(fixtures.circuit_visible)
    .fetch_one(&pool)
    .await?;
    assert_eq!(duplicates, 1, "the conflict stored no second row");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// A mutation-only caller edits and deletes its assignment without any read right
/// of its own or of the references: the child decision is the only authority, an
/// unchanged reference needs no new read, a changed reference is refused until it
/// is readable (and stores nothing meanwhile), and a delete of a missing row keeps
/// the endpoint's 404 for an authorized caller while an unauthorized caller gets
/// the refusal before the lookup.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_update_and_delete_decide_their_own_identity() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_mutate", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;
    let suffix = fixtures.suffix.clone();

    let (user, username) = seed_restricted_user(&pool, "pip368-cga-mutate").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment update {user}"),
            "allow",
            "UPDATE",
            fixtures.assignment_a,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The scalar update carries the same structural ids with no label, because the
    // caller holds no read right on the referenced classes.
    let (status, echoed) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"priority": "tertiary"})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a mutation-only caller updates: {echoed}"
    );
    assert_eq!(response_keys(&echoed), ASSIGNMENT_KEYS.to_vec());
    assert_eq!(echoed["priority"], json!("tertiary"));
    assert!(
        echoed["group_name"].is_null() && echoed["member"]["label"].is_null(),
        "the echo withholds labels the caller cannot read: {echoed}"
    );
    assert_eq!(
        echoed["group_id"],
        json!(fixtures.group_visible.to_string())
    );
    assert_eq!(
        echoed["member"]["object_id"],
        json!(fixtures.circuit_visible.to_string())
    );

    // Re-sending the stored reference is not a new attachment: no read is needed.
    let (status, _) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"member": {"object_type": "circuits.circuit", "object_id": fixtures.circuit_visible}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged reference needs no new read right"
    );

    // A changed group is refused until it is readable, and the stored reference
    // stays as it was.
    let (status, _) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"group_id": fixtures.group_hidden})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed group needs its own read right"
    );
    let untouched: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('group_id', group_id, 'member_id', member_id, 'priority', priority) \
         FROM circuits_circuitgroupassignment WHERE id = $1",
    )
    .bind(fixtures.assignment_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        untouched["group_id"],
        json!(fixtures.group_visible.to_string())
    );
    assert_eq!(untouched["priority"], json!("tertiary"));

    // A changed member kind is refused the same way and stores nothing.
    let (status, _) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"member": {"object_type": "circuits.virtualcircuit", "object_id": fixtures.virtual_circuit}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed member needs its own read right"
    );
    let untouched: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('member_id', member_id, 'member_type', ct.model) \
         FROM circuits_circuitgroupassignment a JOIN inventory_content_type ct ON ct.id = a.member_type_id \
         WHERE a.id = $1",
    )
    .bind(fixtures.assignment_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        untouched["member_id"],
        json!(fixtures.circuit_visible.to_string())
    );
    assert_eq!(untouched["member_type"], json!("circuit"));

    // The narrow reference allowance makes exactly the named change work.
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment mutate group read {user}"),
            "allow",
            "READ",
            fixtures.group_hidden,
        ),
    )
    .await?;
    let (status, narrowed) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"group_id": fixtures.group_hidden})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the readable group change is stored: {narrowed}"
    );
    assert_eq!(
        narrowed["group_id"],
        json!(fixtures.group_hidden.to_string())
    );
    assert_eq!(
        narrowed["group_name"],
        json!(format!("hidden-group-{suffix}")),
        "the readable group label appears in the echo"
    );
    assert!(
        narrowed["member"]["label"].is_null(),
        "the unreadable member label stays withheld: {narrowed}"
    );

    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment mutate member read {user}"),
            "allow",
            "READ",
            fixtures.virtual_circuit,
        ),
    )
    .await?;
    let (status, changed) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"member": {"object_type": "circuits.virtualcircuit", "object_id": fixtures.virtual_circuit}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the readable member change is stored"
    );
    assert_eq!(
        changed["member"]["object_type"],
        json!("circuits.virtualcircuit")
    );
    assert_eq!(
        changed["member"]["object_id"],
        json!(fixtures.virtual_circuit.to_string())
    );
    assert_eq!(
        changed["member"]["label"],
        json!(format!("visible-virtual-{suffix}"))
    );

    // A missing reference is a refused payload, and the stored row is unchanged.
    let (status, _) = request(
        &harness.app,
        &cookie,
        "PATCH",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        Some(json!({"group_id": Uuid::now_v7()})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing reference is a refused payload"
    );
    let still: Uuid =
        sqlx::query_scalar("SELECT group_id FROM circuits_circuitgroupassignment WHERE id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(still, fixtures.group_hidden);

    // Delete is refused before any lookup for a caller without Delete authority,
    // and an authorized delete of a missing row keeps the endpoint's 404.
    let (status, _) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the missing Delete grant is refused before the row is looked up"
    );
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{ASSIGNMENTS}/{}", Uuid::now_v7()),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an authorized delete of a missing row keeps the existing 404"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 assignment delete {user}"),
            "allow",
            "DELETE",
            fixtures.assignment_a,
        ),
    )
    .await?;
    let (status, _) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{ASSIGNMENTS}/{}", fixtures.assignment_a),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a mutation-only caller deletes its own row"
    );
    let gone: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuitgroupassignment WHERE id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(gone, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The update payload keeps its tag and custom-field semantics: a declared value
/// is stored, an unknown key is refused without touching the row, a blank secret
/// is a clear, a re-sent `****` keeps the bound secret, tags bind on a real
/// catalogue identity, and deleting the assignment retires its secret consumer.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn assignment_write_custom_fields_tags_and_secret_lifecycle() -> TestResult {
    let harness = isolated_app::harness("pip368_cga_write_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let fixtures = fixtures(&pool).await?;
    let suffix = unique_suffix();
    let note_field = format!("cga_write_note_{suffix}");
    let secret_field = format!("cga_write_secret_{suffix}");
    create_assignment_field(&harness, &note_field, false).await?;
    create_assignment_field(&harness, &secret_field, true).await?;
    let path = format!("{ASSIGNMENTS}/{}", fixtures.assignment_a);
    let tag = create_tag(&harness.app, &harness.cookie, &suffix).await?;

    let (status, stored) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"custom_fields": {note_field.clone(): "first"}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the declared value stores: {stored}"
    );
    assert_eq!(stored["custom_fields"][&note_field], json!("first"));

    // An unknown key is the custom-field owner's refusal, and the stored document
    // is not rewritten.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"custom_fields": {format!("unknown_{suffix}"): "x"}})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an unknown custom-field key is refused"
    );
    let document: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM circuits_circuitgroupassignment WHERE id = $1",
    )
    .bind(fixtures.assignment_a)
    .fetch_one(&pool)
    .await?;
    assert_eq!(document[&note_field], json!("first"));

    // A real tag identity binds through the canonical membership authority.
    let (status, tagged) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"tags": [tag]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the tag binds: {tagged}");
    assert_eq!(tagged["tags"], json!([tag.to_string()]));

    // A secret binds, is masked on the echo, and never enters the JSONB column.
    let (status, masked) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"custom_fields": {secret_field.clone(): "assignment-writer-secret"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the secret binds: {masked}");
    assert_eq!(masked["custom_fields"][&secret_field], json!("****"));
    let document: Value = sqlx::query_scalar(
        "SELECT custom_field_data FROM circuits_circuitgroupassignment WHERE id = $1",
    )
    .bind(fixtures.assignment_a)
    .fetch_one(&pool)
    .await?;
    assert!(
        !document.to_string().contains("assignment-writer-secret"),
        "the secret cleartext never enters the JSONB column: {document}"
    );
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert!(bindings > 0, "the secret consumer binding exists");

    // Re-sending the mask keeps the existing secret (no new intent, no clear).
    let (status, kept) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"custom_fields": {secret_field.clone(): "****"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the mask round-trip is accepted");
    assert_eq!(kept["custom_fields"][&secret_field], json!("****"));
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert!(bindings > 0, "a re-sent mask keeps the bound secret");

    // A blank value is the owner's clear: the consumer binding is retired.
    let (status, cleared) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"custom_fields": {secret_field.clone(): ""}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the blank value clears: {cleared}");
    assert_eq!(cleared["custom_fields"][&secret_field], Value::Null);
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(bindings, 0, "a cleared secret retires its consumer binding");

    // Rebind, then delete the assignment: the shared guard retires the consumer.
    let (status, _) = request(
        &harness.app,
        &harness.cookie,
        "PATCH",
        &path,
        Some(json!({"custom_fields": {secret_field.clone(): "assignment-delete-secret"}})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = request(&harness.app, &harness.cookie, "DELETE", &path, None).await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "the assignment deletes");
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bindings, 0,
        "deleting the assignment retires its secret consumer"
    );
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuitgroupassignment WHERE id = $1")
            .bind(fixtures.assignment_a)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}
