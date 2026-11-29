//! PIP-368: circuit terminations (`circuits.circuittermination`) are read through
//! the caller's typed Inventory row predicate, every mutation is decided by the
//! canonical transactional writer, and the exposed `custom_fields` value is the
//! canonical caller-scoped mask of the stored document.
//!
//! The route mount is `/api/v1/inventory/circuit-terminations`. The class is a
//! registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys, so the typed `object_type`
//! fixtures below are seeded directly and labelled — that shape is not publicly
//! authorable and the matrix is unchanged.
//!
//! `circuit_id` carries no foreign key. The required parent is therefore decided
//! by this writer: existence plus `Read` on the persisted circuit row, on a create
//! and on an update that actually changes the parent, never on an unchanged
//! reference. The response is the stored row, and the stored custom-field
//! document is only ever returned through the canonical masked view.
//!
//! Every case is `#[ignore]` and needs the isolated PostgreSQL/Redis fixture.

mod common;
#[path = "common/isolated_app.rs"]
mod isolated_app;

use axum::Router;
use axum::http::StatusCode;
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, unique_suffix};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const TERMINATIONS: &str = "/api/v1/inventory/circuit-terminations";
const CIRCUITS: &str = "/api/v1/inventory/circuits";
const PROVIDERS: &str = "/api/v1/inventory/providers";
const TYPES: &str = "/api/v1/inventory/circuit-types";
const CUSTOM_FIELDS: &str = "/api/v1/custom-fields";

/// The exact single-object surface: the eight payload columns plus the row id and
/// the canonical masked custom-field view.
const TERMINATION_KEYS: [&str; 10] = [
    "circuit_id",
    "custom_fields",
    "description",
    "id",
    "mark_connected",
    "port_speed",
    "pp_info",
    "term_side",
    "upstream_speed",
    "xconnect_id",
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

async fn create_provider(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        PROVIDERS,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("provider create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("provider id")?)?)
}

async fn create_circuit_type(app: &Router, cookie: &str, name: &str) -> TestResult<Uuid> {
    let (status, body) = request(
        app,
        cookie,
        "POST",
        TYPES,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("circuit type create answered {status}: {body}").into());
    }
    Ok(Uuid::parse_str(body["id"].as_str().ok_or("type id")?)?)
}

async fn create_circuit(
    app: &Router,
    cookie: &str,
    cid: &str,
    provider: Uuid,
    circuit_type: Uuid,
) -> TestResult<Uuid> {
    let (status, created) = request(
        app,
        cookie,
        "POST",
        CIRCUITS,
        Some(json!({
            "cid": cid,
            "status": "active",
            "provider_id": provider.to_string(),
            "type_id": circuit_type.to_string(),
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("circuit create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(
        created["id"].as_str().ok_or("circuit id")?,
    )?)
}

fn termination_body(circuit: Uuid, term_side: &str) -> Value {
    json!({
        "term_side": term_side,
        "circuit_id": circuit.to_string(),
    })
}

async fn create_termination(
    app: &Router,
    cookie: &str,
    circuit: Uuid,
    term_side: &str,
) -> TestResult<Uuid> {
    let (status, created) = request(
        app,
        cookie,
        "POST",
        TERMINATIONS,
        Some(termination_body(circuit, term_side)),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("termination create answered {status}: {created}").into());
    }
    Ok(Uuid::parse_str(
        created["id"].as_str().ok_or("termination id")?,
    )?)
}

/// The stored anchor of one termination row, including the columns the payload
/// does not own. A response value is compared with the database, not with a
/// restated fixture constant.
struct TerminationRow {
    term_side: String,
    circuit_id: Uuid,
    xconnect_id: String,
    pp_info: String,
    port_speed: Option<i32>,
    upstream_speed: Option<i32>,
    mark_connected: bool,
    description: String,
    tags: Vec<String>,
    custom_field_data: Value,
    external_id: Option<i64>,
    synced_at_is_null: bool,
}

#[allow(clippy::type_complexity)]
async fn stored_termination(pool: &sqlx::PgPool, id: Uuid) -> TestResult<TerminationRow> {
    let row: (
        String,
        Uuid,
        String,
        String,
        Option<i32>,
        Option<i32>,
        bool,
        String,
        Vec<String>,
        Value,
        Option<i64>,
        bool,
    ) = sqlx::query_as(
        "SELECT term_side, circuit_id, xconnect_id, pp_info, port_speed, upstream_speed, \
         mark_connected, description, tags, custom_field_data, external_id, \
         piping_synced_at IS NULL FROM circuits_circuittermination WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(TerminationRow {
        term_side: row.0,
        circuit_id: row.1,
        xconnect_id: row.2,
        pp_info: row.3,
        port_speed: row.4,
        upstream_speed: row.5,
        mark_connected: row.6,
        description: row.7,
        tags: row.8,
        custom_field_data: row.9,
        external_id: row.10,
        synced_at_is_null: row.11,
    })
}

fn assert_payload_row(row: &Value, stored: &TerminationRow) {
    assert_eq!(row["term_side"], json!(stored.term_side.as_str()));
    assert_eq!(row["circuit_id"], json!(stored.circuit_id.to_string()));
    assert_eq!(row["xconnect_id"], json!(stored.xconnect_id.as_str()));
    assert_eq!(row["pp_info"], json!(stored.pp_info.as_str()));
    assert_eq!(row["port_speed"], json!(stored.port_speed));
    assert_eq!(row["upstream_speed"], json!(stored.upstream_speed));
    assert_eq!(row["mark_connected"], json!(stored.mark_connected));
    assert_eq!(row["description"], json!(stored.description.as_str()));
}

async fn termination_rows_with_side(
    pool: &sqlx::PgPool,
    circuit: Uuid,
    term_side: &str,
) -> TestResult<i64> {
    let count = sqlx::query_scalar(
        "SELECT count(*) FROM circuits_circuittermination WHERE circuit_id = $1 AND term_side = $2",
    )
    .bind(circuit)
    .bind(term_side)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

/// A real managed custom-field definition for the class, created through the
/// canonical endpoint: the definition service only refuses admin models and a
/// registered type whose declared capabilities forbid custom fields, so this
/// class accepts one and its default is what a masked response carries.
async fn create_text_field_definition(
    app: &Router,
    cookie: &str,
    pool: &sqlx::PgPool,
    name: &str,
) -> TestResult {
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type \
         WHERE app_label = 'circuits' AND model = 'circuittermination'",
    )
    .fetch_one(pool)
    .await?;
    let (status, body) = request(
        app,
        cookie,
        "POST",
        CUSTOM_FIELDS,
        Some(json!({
            "name": name,
            "label": name,
            "field_type": "text",
            "default_value": "masked-default",
            "object_types": [content_type_id.to_string()],
        })),
    )
    .await?;
    if status != StatusCode::CREATED {
        return Err(format!("custom field create answered {status}: {body}").into());
    }
    Ok(())
}

/// The collection is admitted by a resource-level `Read` with an object deny
/// hiding one row from page, total, search and detail; a single object-scoped
/// allow is a positive read; a request with no read grant is refused; and the
/// exposed custom fields are the canonical masked view, never the stored document.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_termination_read_scope_and_canonical_custom_field_mask() -> TestResult {
    let harness = isolated_app::harness("pip368_cterm_read", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("ct-p-{suffix}")).await?;
    let circuit_type =
        create_circuit_type(&harness.app, &harness.cookie, &format!("ct-t-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("ct-parent-{suffix}"),
        provider,
        circuit_type,
    )
    .await?;
    let visible = create_termination(&harness.app, &harness.cookie, parent, "A").await?;
    let denied = create_termination(&harness.app, &harness.cookie, parent, "Z").await?;

    // The stored document carries a key no definition covers: the canonical mask
    // must not echo it, and no read may rewrite the stored JSONB.
    sqlx::query(
        "UPDATE circuits_circuittermination SET custom_field_data = $2, \
         description = 'visible termination', mark_connected = TRUE WHERE id = $1",
    )
    .bind(visible)
    .bind(json!({"raw_only": "leak"}))
    .execute(&pool)
    .await?;
    // The definition name follows the canonical `^[a-z][a-z0-9_]{0,49}$` key
    // contract; `unique_suffix` is twelve lowercase hex digits, so this key stays
    // within it without weakening the production validator.
    let field = format!("ct_field_{}", unique_suffix());
    create_text_field_definition(&harness.app, &harness.cookie, &pool, &field).await?;
    let mut masked_map = serde_json::Map::new();
    masked_map.insert(field, json!("masked-default"));
    let masked = Value::Object(masked_map);

    // A resource-level READ plus a row deny.
    let (reader, reader_username) = seed_restricted_user(&pool, "pip368-ct-read").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(reader, &format!("pip368 ct read {reader}"), &["READ"]),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            reader,
            &format!("pip368 ct row deny {reader}"),
            "deny",
            "READ",
            denied,
        ),
    )
    .await?;
    let reader_cookie = login(&harness.app, &reader_username).await?;

    let page = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&page), 1, "the denied row is hidden from the total");
    assert_eq!(item_ids(&page), vec![visible.to_string()]);
    let row = item(&page, visible);
    assert_eq!(
        response_keys(&row),
        TERMINATION_KEYS.to_vec(),
        "the list row is exactly the termination DTO: {row}"
    );
    assert_eq!(
        row["custom_fields"], masked,
        "the list row carries the canonical masked view, not the stored document: {row}"
    );
    assert!(
        row.get("raw_only").is_none() && row["custom_fields"].get("raw_only").is_none(),
        "an undefined stored key is not echoed: {row}"
    );
    let stored = stored_termination(&pool, visible).await?;
    assert_payload_row(&row, &stored);
    assert_eq!(
        stored.custom_field_data,
        json!({"raw_only": "leak"}),
        "no read rewrites the stored custom-field document"
    );

    // A hidden row reads as missing, not as a refused identity.
    let (status, _) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a hidden row reads as missing"
    );
    let (status, detail) = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the visible row is readable");
    assert_eq!(
        response_keys(&detail),
        TERMINATION_KEYS.to_vec(),
        "the detail row is exactly the termination DTO: {detail}"
    );
    assert_eq!(detail["custom_fields"], masked);

    // Search and paging describe the same filtered set.
    let searched = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?search=visible%20termination"),
        None,
    )
    .await?
    .1;
    assert_eq!(total(&searched), 1);
    assert_eq!(item_ids(&searched), vec![visible.to_string()]);
    let hidden_search = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?search=Z"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&hidden_search),
        0,
        "the denied row is not searchable either"
    );
    let empty = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=10&offset=1000"),
        None,
    )
    .await?
    .1;
    assert!(item_ids(&empty).is_empty(), "the empty page stays empty");
    assert_eq!(
        total(&empty),
        1,
        "the empty page reports the same filtered total"
    );

    // The declared filters and the sort registry run over the same visible set.
    for path in [
        format!("{TERMINATIONS}?term_side=A"),
        format!("{TERMINATIONS}?circuit_id={parent}"),
        format!("{TERMINATIONS}?mark_connected=true"),
    ] {
        let filtered = request(&harness.app, &reader_cookie, "GET", &path, None)
            .await?
            .1;
        assert_eq!(
            total(&filtered),
            1,
            "filter selects the visible row: {path}"
        );
        assert_eq!(
            item_ids(&filtered),
            vec![visible.to_string()],
            "the filter keeps the visible row: {path}"
        );
    }
    let not_connected = request(
        &harness.app,
        &reader_cookie,
        "GET",
        &format!("{TERMINATIONS}?mark_connected=false"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&not_connected),
        0,
        "the hidden row does not leak through a filter value of its own"
    );
    for path in [
        format!("{TERMINATIONS}?sort=description&order=desc"),
        format!("{TERMINATIONS}?sort=port_speed&order=asc"),
        format!("{TERMINATIONS}?sort=term_side&order=desc&limit=10"),
    ] {
        let (status, sorted) = request(&harness.app, &reader_cookie, "GET", &path, None).await?;
        assert_eq!(status, StatusCode::OK, "sort is served: {path} {sorted}");
        assert_eq!(total(&sorted), 1, "sort keeps the filtered total: {path}");
    }

    // A single object-scoped allow is a positive read on its own identity.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-ct-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            object_user,
            &format!("pip368 ct object read {object_user}"),
            "allow",
            "READ",
            visible,
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, detail) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{TERMINATIONS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped allow admits itself"
    );
    assert_eq!(response_keys(&detail), TERMINATION_KEYS.to_vec());
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{TERMINATIONS}/{denied}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "another row stays outside the object scope"
    );

    // No applicable read grant is refused, and the refusal is not a hidden row.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-ct-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{TERMINATIONS}?limit=10"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{TERMINATIONS}/{visible}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a detail read with no grant is refused, not hidden"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Create needs `Create` on the row and `Read` on the required parent it attaches;
/// the parent column has no foreign key, so a missing parent is this writer's own
/// validation refusal. The response is the stored row with the canonical masked
/// custom fields, and the writer never writes the reciprocal circuit pointers.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_termination_create_requires_readable_parent_circuit() -> TestResult {
    let harness = isolated_app::harness("pip368_cterm_create", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cc-p-{suffix}")).await?;
    let circuit_type =
        create_circuit_type(&harness.app, &harness.cookie, &format!("cc-t-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cc-parent-{suffix}"),
        provider,
        circuit_type,
    )
    .await?;

    // No Create right at all: refused, nothing stored.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-cc-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "POST",
        TERMINATIONS,
        Some(termination_body(parent, "A")),
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Create right is refused");
    assert_eq!(termination_rows_with_side(&pool, parent, "A").await?, 0);

    // Coarse Create alone attaches nothing: the required parent still needs its
    // own read decision.
    let (create_user, create_username) = seed_restricted_user(&pool, "pip368-cc-create").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            create_user,
            &format!("pip368 ct create only {create_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let create_cookie = login(&harness.app, &create_username).await?;
    let (status, refused) = request(
        &harness.app,
        &create_cookie,
        "POST",
        TERMINATIONS,
        Some(termination_body(parent, "A")),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable parent refuses the attachment: {refused}"
    );
    assert_eq!(termination_rows_with_side(&pool, parent, "A").await?, 0);

    // Create plus a parent read attaches and stores the payload row.
    let (full_user, full_username) = seed_restricted_user(&pool, "pip368-cc-full").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            full_user,
            &format!("pip368 ct full create {full_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            full_user,
            &format!("pip368 ct parent read {full_user}"),
            "allow",
            "READ",
            parent,
        ),
    )
    .await?;
    let full_cookie = login(&harness.app, &full_username).await?;
    let (status, created) = request(
        &harness.app,
        &full_cookie,
        "POST",
        TERMINATIONS,
        Some(json!({
            "term_side": "A",
            "circuit_id": parent.to_string(),
            "xconnect_id": "xc-1",
            "pp_info": "pp-1",
            "port_speed": 0,
            "upstream_speed": 1000,
            "mark_connected": true,
            "description": "first end",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a readable parent is admitted: {created}"
    );
    assert_eq!(
        response_keys(&created),
        TERMINATION_KEYS.to_vec(),
        "the create response is exactly the termination DTO: {created}"
    );
    let id = Uuid::parse_str(created["id"].as_str().ok_or("created id")?)?;
    let stored = stored_termination(&pool, id).await?;
    assert_payload_row(&created, &stored);
    assert_eq!(
        stored.port_speed,
        Some(0),
        "a zero speed is stored, not dropped"
    );
    assert_eq!(stored.upstream_speed, Some(1000));
    assert!(stored.mark_connected);
    assert_eq!(
        created["custom_fields"],
        json!({}),
        "the create response is the stored masked view, not a payload echo: {created}"
    );
    assert!(stored.tags.is_empty(), "the payload writes no tags");
    assert_eq!(stored.external_id, None, "the payload writes no import id");
    assert!(
        stored.synced_at_is_null,
        "the payload writes no import watermark"
    );

    // No reciprocal pointer write on the parent circuit.
    let (pointer_a, pointer_z): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT termination_a_id, termination_z_id FROM circuits_circuit WHERE id = $1",
    )
    .bind(parent)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        pointer_a, None,
        "the writer does not write circuit termination_a_id"
    );
    assert_eq!(
        pointer_z, None,
        "the writer does not write circuit termination_z_id"
    );

    // The parent column has no foreign key, so existence is the writer's own
    // check: an absent parent is a validation refusal and nothing is stored.
    let fabricated = Uuid::now_v7();
    let (missing_user, missing_username) = seed_restricted_user(&pool, "pip368-cc-missing").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            missing_user,
            &format!("pip368 ct missing create {missing_user}"),
            &["CREATE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            missing_user,
            &format!("pip368 ct fabricated parent read {missing_user}"),
            "allow",
            "READ",
            fabricated,
        ),
    )
    .await?;
    let missing_cookie = login(&harness.app, &missing_username).await?;
    let (status, refused) = request(
        &harness.app,
        &missing_cookie,
        "POST",
        TERMINATIONS,
        Some(termination_body(fabricated, "A")),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "an absent parent row is a validation refusal: {refused}"
    );
    assert_eq!(termination_rows_with_side(&pool, fabricated, "A").await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update is mutation-only: `Update` on the row, and `Read` only for a parent the
/// payload actually changes. The `PUT` keeps its full-replace contract, the owner
/// columns keep their owners, and the unique `(circuit_id, term_side)` stays a
/// database conflict rather than a writer pre-check.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_termination_update_is_mutation_only_and_full_replace() -> TestResult {
    let harness = isolated_app::harness("pip368_cterm_update", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cu-p-{suffix}")).await?;
    let circuit_type =
        create_circuit_type(&harness.app, &harness.cookie, &format!("cu-t-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cu-parent-{suffix}"),
        provider,
        circuit_type,
    )
    .await?;
    let other_parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cu-parent2-{suffix}"),
        provider,
        circuit_type,
    )
    .await?;
    let termination = create_termination(&harness.app, &harness.cookie, parent, "A").await?;
    // A second termination on the same parent owns the side an update will try.
    let sibling = create_termination(&harness.app, &harness.cookie, parent, "Z").await?;

    // Columns the payload does not own, stored directly: the update must keep
    // every one of them. `tags` is the native `text[]` of canonical tag UUIDs, and
    // its membership guard rejects anything else, so the fixture is a real
    // `inventory_tag` row.
    let tag = Uuid::now_v7();
    let tag_name = format!("ct_tag_{}", unique_suffix());
    sqlx::query(
        "INSERT INTO inventory_tag (id, name, slug, color, description, weight) \
         VALUES ($1, $2, $3, '9e9e9e', '', 0)",
    )
    .bind(tag)
    .bind(&tag_name)
    .bind(&tag_name)
    .execute(&pool)
    .await?;
    sqlx::query(
        "UPDATE circuits_circuittermination SET tags = ARRAY[$2::text], \
         custom_field_data = $3, external_id = 77, piping_synced_at = now() WHERE id = $1",
    )
    .bind(termination)
    .bind(tag.to_string())
    .bind(json!({"raw_only": "kept"}))
    .execute(&pool)
    .await?;
    let before = stored_termination(&pool, termination).await?;

    // Object-scoped Update and no Read anywhere: an unchanged parent needs no new
    // read right.
    let (update_user, update_username) = seed_restricted_user(&pool, "pip368-cu-update").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            update_user,
            &format!("pip368 ct update {update_user}"),
            "allow",
            "UPDATE",
            termination,
        ),
    )
    .await?;
    let update_cookie = login(&harness.app, &update_username).await?;
    let (status, updated) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{TERMINATIONS}/{termination}"),
        Some(json!({
            "term_side": "A",
            "circuit_id": parent.to_string(),
            "xconnect_id": "xc-2",
            "pp_info": "pp-2",
            "port_speed": 2500,
            "upstream_speed": 5000,
            "mark_connected": true,
            "description": "updated end",
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an unchanged parent needs no new read right: {updated}"
    );
    assert_eq!(
        response_keys(&updated),
        TERMINATION_KEYS.to_vec(),
        "the update response is exactly the termination DTO: {updated}"
    );
    let stored = stored_termination(&pool, termination).await?;
    assert_payload_row(&updated, &stored);
    assert_eq!(stored.xconnect_id, "xc-2");
    assert_eq!(stored.pp_info, "pp-2");
    assert_eq!(stored.port_speed, Some(2500));
    assert_eq!(stored.upstream_speed, Some(5000));
    assert_eq!(stored.description, "updated end");
    assert_eq!(
        updated["custom_fields"],
        json!({}),
        "the update response is the stored masked view: {updated}"
    );
    assert_eq!(
        stored.tags, before.tags,
        "the payload keeps the stored tags"
    );
    assert_eq!(
        stored.custom_field_data, before.custom_field_data,
        "the payload keeps the stored custom-field document"
    );
    assert_eq!(
        stored.external_id, before.external_id,
        "the payload keeps the import id"
    );
    assert_eq!(
        stored.synced_at_is_null, before.synced_at_is_null,
        "the payload keeps the import watermark"
    );

    // The full replace also covers omission: every payload column is written and
    // an omitted JSON field resolves to this endpoint's existing default.
    let (status, minimal) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{TERMINATIONS}/{termination}"),
        Some(termination_body(parent, "A")),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{minimal}");
    let stored = stored_termination(&pool, termination).await?;
    assert_payload_row(&minimal, &stored);
    assert_eq!(stored.xconnect_id, "");
    assert_eq!(stored.pp_info, "");
    assert_eq!(stored.description, "");
    assert_eq!(stored.port_speed, None);
    assert_eq!(stored.upstream_speed, None);
    assert!(!stored.mark_connected);
    assert_eq!(
        stored.custom_field_data, before.custom_field_data,
        "an update without a custom-field payload keeps the stored document"
    );

    // A changed parent needs a read of the row it attaches; without it the write
    // is refused and the stored parent stays the old one.
    let (status, refused) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{TERMINATIONS}/{termination}"),
        Some(termination_body(other_parent, "A")),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a changed, unreadable parent is refused: {refused}"
    );
    assert_eq!(
        stored_termination(&pool, termination).await?.circuit_id,
        parent,
        "the refused update stores nothing"
    );

    // The unique `(circuit_id, term_side)` stays the database constraint, so the
    // conflict is decided by the schema rather than pre-checked by the writer. A
    // resource-level Update right covers the sibling identity; no Read is needed
    // because that update keeps its own parent.
    let (root_user, root_username) = seed_restricted_user(&pool, "pip368-cu-root").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            root_user,
            &format!("pip368 ct root update {root_user}"),
            &["UPDATE"],
        ),
    )
    .await?;
    let root_cookie = login(&harness.app, &root_username).await?;
    let (status, conflict) = request(
        &harness.app,
        &root_cookie,
        "PUT",
        &format!("{TERMINATIONS}/{sibling}"),
        Some(termination_body(parent, "A")),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate (circuit_id, term_side) is a conflict: {conflict}"
    );
    assert_eq!(
        stored_termination(&pool, sibling).await?.term_side,
        "Z",
        "the conflicting update stores nothing"
    );

    // With that read the parent moves.
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            update_user,
            &format!("pip368 ct other parent read {update_user}"),
            "allow",
            "READ",
            other_parent,
        ),
    )
    .await?;
    let (status, moved) = request(
        &harness.app,
        &update_cookie,
        "PUT",
        &format!("{TERMINATIONS}/{termination}"),
        Some(termination_body(other_parent, "A")),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a readable new parent is admitted: {moved}"
    );
    assert_eq!(
        stored_termination(&pool, termination).await?.circuit_id,
        other_parent
    );

    // A missing identity keeps this endpoint's existing `404`.
    let (status, _) = request(
        &harness.app,
        &root_cookie,
        "PUT",
        &format!("{TERMINATIONS}/{}", Uuid::now_v7()),
        Some(termination_body(parent, "B")),
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The batch keeps its per-item contract, and delete decides authority on the
/// requested identity before the shared guard: a missing row stays `404`, a
/// refused caller gets `403`, and the unconstrained `Circuit.termination_a_id`
/// pointer is left dangling rather than cleaned up.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_termination_bulk_per_item_and_delete_contract() -> TestResult {
    let harness = isolated_app::harness("pip368_cterm_bulk", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let provider =
        create_provider(&harness.app, &harness.cookie, &format!("cb-p-{suffix}")).await?;
    let circuit_type =
        create_circuit_type(&harness.app, &harness.cookie, &format!("cb-t-{suffix}")).await?;
    let parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cb-parent-{suffix}"),
        provider,
        circuit_type,
    )
    .await?;
    let other_parent = create_circuit(
        &harness.app,
        &harness.cookie,
        &format!("cb-parent2-{suffix}"),
        provider,
        circuit_type,
    )
    .await?;
    let existing = create_termination(&harness.app, &harness.cookie, parent, "A").await?;

    let (bulk_user, bulk_username) = seed_restricted_user(&pool, "pip368-cb-bulk").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_allow(
            bulk_user,
            &format!("pip368 ct bulk create {bulk_user}"),
            &["CREATE", "DELETE"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        &inventory_scoped(
            bulk_user,
            &format!("pip368 ct bulk parent read {bulk_user}"),
            "allow",
            "READ",
            parent,
        ),
    )
    .await?;
    let bulk_cookie = login(&harness.app, &bulk_username).await?;

    // Item 2 duplicates the stored `(parent, A)`; item 3 names a parent the caller
    // may not read. The accepted sibling still persists and both failures are
    // reported at their one-based index.
    let (status, batch) = request(
        &harness.app,
        &bulk_cookie,
        "POST",
        &format!("{TERMINATIONS}/bulk"),
        Some(json!({
            "items": [
                {
                    "term_side": "Z",
                    "circuit_id": parent.to_string(),
                    "description": "bulk end",
                },
                {
                    "term_side": "A",
                    "circuit_id": parent.to_string(),
                },
                {
                    "term_side": "A",
                    "circuit_id": other_parent.to_string(),
                },
            ]
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the per-item batch answers 200: {batch}"
    );
    let created = batch["created"].as_array().cloned().unwrap_or_default();
    assert_eq!(created.len(), 1, "one sibling is created: {batch}");
    assert_eq!(
        response_keys(&created[0]),
        TERMINATION_KEYS.to_vec(),
        "a bulk row is exactly the termination DTO: {batch}"
    );
    assert_eq!(created[0]["custom_fields"], json!({}));
    let errors = batch["errors"].as_array().cloned().unwrap_or_default();
    assert_eq!(errors.len(), 2, "each rejected item is reported: {batch}");
    assert_eq!(errors[0]["index"], json!(2));
    assert_eq!(errors[1]["index"], json!(3));
    assert_eq!(
        termination_rows_with_side(&pool, parent, "Z").await?,
        1,
        "the accepted sibling persisted"
    );
    assert_eq!(
        termination_rows_with_side(&pool, other_parent, "A").await?,
        0,
        "an unreadable parent stored nothing"
    );

    // A caller without a Delete right is refused on the requested identity.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-cb-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{existing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no Delete right is refused");

    // An authorized delete of an absent row keeps this endpoint's `404`.
    let missing = Uuid::now_v7();
    let (status, _) = request(
        &harness.app,
        &bulk_cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{missing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND, "an absent row is a 404");

    // The circuit pointer is an unconstrained id: deleting the termination it
    // names leaves the pointer in place, exactly as before this writer.
    sqlx::query("UPDATE circuits_circuit SET termination_a_id = $2 WHERE id = $1")
        .bind(parent)
        .bind(existing)
        .execute(&pool)
        .await?;
    let (status, _) = request(
        &harness.app,
        &bulk_cookie,
        "DELETE",
        &format!("{TERMINATIONS}/{existing}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuittermination WHERE id = $1")
            .bind(existing)
            .fetch_one(&pool)
            .await?;
    assert_eq!(remaining, 0, "the row is gone");
    let pointer: Option<Uuid> =
        sqlx::query_scalar("SELECT termination_a_id FROM circuits_circuit WHERE id = $1")
            .bind(parent)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        pointer,
        Some(existing),
        "the dangling circuit pointer is preserved, not cleaned up"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
