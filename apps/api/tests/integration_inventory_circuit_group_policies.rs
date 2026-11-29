//! PIP-368: circuit-group reads are scoped by the caller's typed Inventory row
//! predicate, and the collection read is a typed candidate set instead of a
//! coarse Inventory veto. Every mutation is decided by the canonical authorizer
//! inside the writer's transaction, so no coarse Inventory preflight stands in
//! for a per-object decision.
//!
//! The route mount is `/api/v1/inventory/circuit-groups`. `circuits.circuitgroup`
//! is a registered coarse public type: the classifier derives its row across the
//! object-reference registry with no attribute keys and there is no explicit
//! policy row, so the typed `object_type` fixtures below are seeded directly and
//! labelled — that shape is not publicly authorable and the matrix is unchanged.
//! The cases assert that refusal against the canonical policy route rather than
//! stating it.
//!
//! The read fixtures are stored rows with a real `tenancy_tenant` row behind
//! `tenant_id`, because that column carries an FK. A writer case seeds the row
//! directly when it needs stored state the payload cannot produce (tags, the
//! custom-field document, the import watermark), and drives the public routes for
//! everything the payload owns.
//!
//! `CircuitGroup` serialises its `custom_fields`, so the response carries the
//! canonical masked custom-field view and never the stored JSONB document. The
//! masking cases bind a secret through the canonical custom-field and secrets
//! owners, exactly as a real stored row is masked.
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
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const CIRCUIT_GROUPS: &str = "/api/v1/inventory/circuit-groups";
const CIRCUIT_GROUP_TOKEN: &str = "circuits.circuitgroup";

/// The exact response surface: the payload columns, the tenant reference and the
/// masked custom-field document. A circuit group carries no `owner_id`, no `tags`
/// and no derived member count on this route.
const CIRCUIT_GROUP_KEYS: [&str; 7] = [
    "comments",
    "custom_fields",
    "description",
    "id",
    "name",
    "slug",
    "tenant_id",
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

/// A typed policy seeded directly. Circuit-group scoping is derived coarse, so
/// the public writer rejects an `object_type`-discriminated policy for it; the
/// fixture is labelled for that reason and the cache is bumped.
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

fn slugs(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item["slug"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn total(body: &Value) -> u64 {
    body["total"].as_u64().unwrap_or(u64::MAX)
}

/// A real `tenancy_tenant` row: `circuits_circuitgroup.tenant_id` is an FK, so a
/// circuit-group fixture that names a tenant needs the referenced row to exist.
async fn seed_tenant(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tenant-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO tenancy_tenant (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, '', '')",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// One stored circuit group with explicit scalars, so a read proven here is the
/// stored value rather than a value the payload echoed back.
async fn seed_group(
    pool: &sqlx::PgPool,
    name: &str,
    slug: &str,
    tenant_id: Option<Uuid>,
    description: &str,
    comments: &str,
) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuitgroup \
         (id, custom_field_data, name, slug, description, tenant_id, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(name)
    .bind(slug)
    .bind(description)
    .bind(tenant_id)
    .bind(comments)
    .execute(pool)
    .await?;
    Ok(id)
}

/// One real custom-field definition scoped to the circuit-group content type,
/// created through the production definition service: this is what proves the
/// subject is genuinely registered, never a claim derived from registry absence.
async fn create_group_field(
    harness: &isolated_app::Harness,
    field: &str,
    is_secret: bool,
) -> TestResult {
    let pool = harness.state.db_pool.clone();
    let content_type_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM inventory_content_type \
         WHERE app_label = 'circuits' AND model = 'circuitgroup'",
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

/// Bind a managed secret to a stored circuit group through the canonical
/// custom-field writer and secrets owner — the same port the REST writers use.
/// The route has no custom-field payload, so this is fixture state on a real
/// stored row, not an invented write API.
async fn bind_group_secret(
    state: &piping_backend::app::AppState,
    id: Uuid,
    field_name: &str,
) -> TestResult {
    let mut incoming = serde_json::Map::new();
    incoming.insert(
        field_name.to_string(),
        json!("circuit-group-secret-cleartext"),
    );
    let outcome = state
        .services
        .custom_field_values
        .write_for_entity_token(CIRCUIT_GROUP_TOKEN, &incoming, Default::default())
        .await?;
    state
        .services
        .custom_field_values
        .apply_secret_intents(id, outcome.secret_intents)
        .await?;
    Ok(())
}

/// Reads are scoped by the caller's typed Inventory row predicate: a real
/// object-scoped `inventory:<id>` READ allow without any resource-level read
/// reads exactly that one group, a broad read keeps the class while a `deny` row
/// hides its own object, the existing tenant filter and sort still apply to the
/// visible set, the stored scalars round-trip exactly, another class's typed
/// grant admits nothing, and no applicable grant is refused instead of rendered
/// as an empty page.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_read_scope_page_search_filter_sort_and_detail() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();

    let tenant_a = seed_tenant(&pool, "cg-a").await?;
    let tenant_b = seed_tenant(&pool, "cg-b").await?;

    let alpha_description = "  Описание alpha — exact  ";
    let alpha_comments = " комментарий alpha\nвторая строка ";
    let alpha = seed_group(
        &pool,
        &format!("cg-alpha-{suffix}"),
        &format!("a-{suffix}"),
        Some(tenant_a),
        alpha_description,
        alpha_comments,
    )
    .await?;
    let beta = seed_group(
        &pool,
        &format!("cg-beta-{suffix}"),
        &format!("b-{suffix}"),
        Some(tenant_a),
        "beta description",
        "",
    )
    .await?;
    let gamma = seed_group(
        &pool,
        &format!("cg-gamma-{suffix}"),
        &format!("c-{suffix}"),
        Some(tenant_b),
        "gamma description",
        "",
    )
    .await?;
    let denied = seed_group(
        &pool,
        &format!("cg-denied-{suffix}"),
        &format!("d-{suffix}"),
        Some(tenant_b),
        "denied description",
        "",
    )
    .await?;
    let denied_slug: String =
        sqlx::query_scalar("SELECT slug FROM circuits_circuitgroup WHERE id = $1")
            .bind(denied)
            .fetch_one(&pool)
            .await?;
    let db_total: i64 = sqlx::query_scalar("SELECT count(*) FROM circuits_circuitgroup")
        .fetch_one(&pool)
        .await?;

    // The public writer refuses a typed `circuits.circuitgroup` policy: the class
    // is derived coarse, so the typed fixtures below are seeded directly.
    let (user, username) = seed_restricted_user(&pool, "pip368-cg-read").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 circuit group typed authoring {user}"),
            "effect": "deny",
            "actions": ["READ"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": CIRCUIT_GROUP_TOKEN}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated circuits.circuitgroup policy is not publicly authorable: \
         {refused}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            user,
            &format!("pip368 circuit group read {user}"),
            &["READ"],
        ),
    )
    .await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit group row deny {user}"),
            "deny",
            "READ",
            denied,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    let expected_visible = (db_total - 1) as u64;
    let page = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&page),
        expected_visible,
        "every stored group except the denied row is visible"
    );
    for visible in [alpha, beta, gamma] {
        assert!(item_ids(&page).contains(&visible.to_string()));
    }
    assert!(!item_ids(&page).contains(&denied.to_string()));
    let row = item(&page, alpha);
    assert_eq!(
        response_keys(&row),
        CIRCUIT_GROUP_KEYS.to_vec(),
        "the list row is exactly the circuit-group DTO: {row}"
    );
    assert_eq!(
        row["tenant_id"],
        json!(tenant_a.to_string()),
        "the list row carries the stored tenant reference"
    );
    assert!(
        row["custom_fields"].is_object(),
        "the list row carries the masked custom-field view, not the stored document: {row}"
    );

    let searched = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={denied_slug}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&searched),
        0,
        "the denied row must not match search, so the count follows the visible set"
    );

    let empty_offset = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&limit=1&offset=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&empty_offset),
        expected_visible,
        "an empty page past the visible end keeps the filtered total"
    );
    assert!(item_ids(&empty_offset).is_empty());

    let tenant_filtered = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&tenant_id={tenant_a}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&tenant_filtered),
        2,
        "the existing tenant filter keeps only the visible rows of that tenant"
    );
    let mut filtered_ids = item_ids(&tenant_filtered);
    filtered_ids.sort();
    let mut expected_ids = vec![alpha.to_string(), beta.to_string()];
    expected_ids.sort();
    assert_eq!(filtered_ids, expected_ids);

    let sorted = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&sort=slug&order=desc&limit=100"),
        None,
    )
    .await?
    .1;
    let descending_slugs = slugs(&sorted);
    assert_eq!(
        descending_slugs.len(),
        expected_visible as usize,
        "the existing slug sort orders the visible set: {sorted}"
    );
    assert!(
        descending_slugs.windows(2).all(|pair| pair[0] >= pair[1]),
        "sort=slug&order=desc is descending: {descending_slugs:?}"
    );

    let (status, _) = request(
        &harness.app,
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}/{denied}"),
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
        &cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a visible single object is readable"
    );
    assert_eq!(
        response_keys(&detail),
        CIRCUIT_GROUP_KEYS.to_vec(),
        "the detail is exactly the circuit-group DTO: {detail}"
    );
    assert_eq!(detail["id"], json!(alpha.to_string()));
    assert_eq!(
        detail["description"],
        json!(alpha_description),
        "the detail returns the stored description byte for byte"
    );
    assert_eq!(
        detail["comments"],
        json!(alpha_comments),
        "the detail returns the stored comments byte for byte"
    );
    assert_eq!(detail["tenant_id"], json!(tenant_a.to_string()));

    // The true public single-object grant: READ on `inventory:<one id>` with no
    // resource-level read at all.
    let (object_user, object_username) = seed_restricted_user(&pool, "pip368-cg-object").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            object_user,
            &format!("pip368 circuit group object read {object_user}"),
            "allow",
            "READ",
            gamma,
        ),
    )
    .await?;
    let object_cookie = login(&harness.app, &object_username).await?;
    let (status, single) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}/{gamma}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "an object-scoped read grant reads its object: {single}"
    );
    assert_eq!(single["id"], json!(gamma.to_string()));
    let object_page = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&limit=100"),
        None,
    )
    .await?;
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
    assert_eq!(item_ids(&object_page.1), vec![gamma.to_string()]);
    let (status, _) = request(
        &harness.app,
        &object_cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}/{beta}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an object outside the grant reads as missing"
    );

    // Class scope: a typed READ allow for this object_type, with no resource-level
    // Inventory read, admits every circuit group.
    let (class_user, class_username) = seed_restricted_user(&pool, "pip368-cg-class").await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 circuit group class read {class_user}"),
        "allow",
        "READ",
        CIRCUIT_GROUP_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_page = request(
        &harness.app,
        &class_cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&class_page),
        db_total as u64,
        "a class-scoped read grant reveals the whole class"
    );

    // Class mismatch: another class's typed read grant admits no circuit group.
    let (other_user, other_username) = seed_restricted_user(&pool, "pip368-cg-other").await?;
    typed_policy(
        &pool,
        other_user,
        &format!("pip368 circuit group other class read {other_user}"),
        "allow",
        "READ",
        "circuits.circuittype",
    )
    .await?;
    let other_cookie = login(&harness.app, &other_username).await?;
    let other_page = request(
        &harness.app,
        &other_cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        total(&other_page),
        0,
        "another class's read grant admits no circuit group"
    );

    // No applicable grant at all is refused, not rendered as an empty page.
    let (_none_user, none_username) = seed_restricted_user(&pool, "pip368-cg-none").await?;
    let none_cookie = login(&harness.app, &none_username).await?;
    let (status, _) = request(&harness.app, &none_cookie, "GET", CIRCUIT_GROUPS, None).await?;
    assert_eq!(status, StatusCode::FORBIDDEN, "no read grant is refused");
    let (status, _) = request(
        &harness.app,
        &none_cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}/{alpha}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the detail read is refused by the same decision"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// `CircuitGroup` exposes `custom_fields`, so the read applies the canonical
/// masked view: a declared non-secret value is returned and a bound secret is
/// never returned raw, on the detail and on the batched list, while the stored
/// JSONB column and the secret binding stay untouched.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_read_masks_stored_custom_fields() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let secret_field = format!("cg_secret_{suffix}");
    let note_field = format!("cg_note_{suffix}");
    create_group_field(&harness, &secret_field, true).await?;
    create_group_field(&harness, &note_field, false).await?;
    let definitions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM custom_field d \
         JOIN custom_field_object_type o ON o.custom_field_id = d.id \
         JOIN inventory_content_type c ON c.id = o.content_type_id \
         WHERE c.app_label = 'circuits' AND c.model = 'circuitgroup' AND d.is_secret",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        definitions, 1,
        "the circuit-group secret definition is a real registered scope"
    );

    // The route has no custom-field payload: the stored row is the source of the
    // masked view.
    let tenant = seed_tenant(&pool, "cg-cf").await?;
    let id = seed_group(
        &pool,
        &format!("cg-cf-{suffix}"),
        &format!("cf-{suffix}"),
        Some(tenant),
        "custom-field read fixture",
        "",
    )
    .await?;
    sqlx::query("UPDATE circuits_circuitgroup SET custom_field_data = $2 WHERE id = $1")
        .bind(id)
        .bind(json!({note_field.clone(): "stored-note"}))
        .execute(&pool)
        .await?;
    bind_group_secret(&harness.state, id, &secret_field).await?;
    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_circuitgroup WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(stored[&note_field], json!("stored-note"));
    assert!(
        !stored
            .to_string()
            .contains("circuit-group-secret-cleartext"),
        "the secret cleartext never enters the JSONB column"
    );

    let (status, detail) = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}/{id}"),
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
    assert!(
        !detail
            .to_string()
            .contains("circuit-group-secret-cleartext"),
        "the detail body carries no cleartext"
    );

    let page = request(
        &harness.app,
        &harness.cookie,
        "GET",
        &format!("{CIRCUIT_GROUPS}?search={suffix}&limit=100"),
        None,
    )
    .await?
    .1;
    assert_eq!(
        item(&page, id)["custom_fields"][&secret_field],
        json!("****"),
        "the list page carries the batched masked view"
    );
    assert_eq!(
        item(&page, id)["custom_fields"][&note_field],
        json!("stored-note")
    );

    let after_reads: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_circuitgroup WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        after_reads, stored,
        "a read never rewrites the stored custom-field document"
    );
    let bindings: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1 AND field_key = $2",
    )
    .bind(id)
    .bind(&secret_field)
    .fetch_one(&pool)
    .await?;
    assert_eq!(bindings, 1, "the secret binding is unchanged by a read");

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// How many rows carry this name, so a refused write is proven to store nothing
/// while the `name` unique constraint stays the real one.
async fn groups_named(pool: &sqlx::PgPool, name: &str) -> TestResult<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM circuits_circuitgroup WHERE name = $1")
            .bind(name)
            .fetch_one(pool)
            .await?,
    )
}

/// The payload-owned scalars of one stored row: the values an update must change
/// or preserve, read from the database rather than from a response body.
async fn group_scalars(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> TestResult<(String, String, String, String, Option<Uuid>)> {
    Ok(sqlx::query_as(
        "SELECT name, slug, description, comments, tenant_id \
         FROM circuits_circuitgroup WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// The columns the request body does not own, so a payload write can be proven
/// not to reset another owner's state.
async fn group_unowned_state(
    pool: &sqlx::PgPool,
    id: Uuid,
) -> TestResult<(Vec<String>, Value, Option<i64>, bool)> {
    Ok(sqlx::query_as(
        "SELECT tags, custom_field_data, external_id, piping_synced_at IS NOT NULL \
         FROM circuits_circuitgroup WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await?)
}

/// A real `inventory_tag` row. `circuits_circuitgroup.tags` is validated by the
/// schema's own tag guard, which accepts only distinct canonical tag ids.
async fn seed_tag(pool: &sqlx::PgPool, prefix: &str) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    let name = format!("{prefix}-tag-{}", unique_suffix());
    sqlx::query(
        "INSERT INTO inventory_tag (id, name, slug, color, description, weight) \
         VALUES ($1, $2, $2, '9e9e9e', '', 0)",
    )
    .bind(id)
    .bind(&name)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A real provider / circuit-type / circuit chain: the circuit-group membership
/// rows reference a persisted member, and the guard's graph is entered by the
/// same rows the schema validates.
async fn seed_circuit_member(pool: &sqlx::PgPool, suffix: &str) -> TestResult<Uuid> {
    let provider = Uuid::now_v7();
    let circuit_type = Uuid::now_v7();
    let circuit = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_provider \
         (id, custom_field_data, name, slug, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '', '')",
    )
    .bind(provider)
    .bind(format!("cg-member-provider-{suffix}"))
    .bind(format!("cg-member-provider-{suffix}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO circuits_circuittype \
         (id, custom_field_data, name, slug, color, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $3, '9e9e9e', '', '')",
    )
    .bind(circuit_type)
    .bind(format!("cg-member-type-{suffix}"))
    .bind(format!("cg-member-type-{suffix}"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO circuits_circuit \
         (id, custom_field_data, cid, status, provider_id, type_id, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, 'active', $3, $4, '', '')",
    )
    .bind(circuit)
    .bind(format!("cg-member-circuit-{suffix}"))
    .bind(provider)
    .bind(circuit_type)
    .execute(pool)
    .await?;
    Ok(circuit)
}

/// One stored membership row for a real circuit member. The route that owns
/// membership writes is a separate phase, so the fixture inserts the row the
/// schema and its `circuits_validate_group_member` trigger accept.
async fn seed_membership(pool: &sqlx::PgPool, group: Uuid, member: Uuid) -> TestResult<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO circuits_circuitgroupassignment \
         (id, group_id, member_type_id, member_id, priority, tags, custom_field_data, \
          created, last_updated) \
         SELECT $1, $2, ct.id, $3, 'primary', ARRAY[]::text[], '{}'::jsonb, NOW(), NOW() \
         FROM inventory_content_type ct \
         WHERE ct.app_label = 'circuits' AND ct.model = 'circuit'",
    )
    .bind(id)
    .bind(group)
    .bind(member)
    .execute(pool)
    .await?;
    Ok(id)
}

/// A create is decided on the candidate row, the tenant it attaches is decided
/// as its own `Read`, and a duplicate name is the canonical classified conflict.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_create_authority_and_tenant_reference() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group_write", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tenant = seed_tenant(&pool, "cg-w").await?;

    // The public writer refuses a typed `circuits.circuitgroup` policy: the class
    // is derived coarse, so the typed create fixture below is seeded directly.
    let (user, username) = seed_restricted_user(&pool, "pip368-cg-create").await?;
    let refused = create_policy(
        &harness.app,
        &harness.cookie,
        &json!({
            "name": format!("pip368 circuit group typed create {user}"),
            "effect": "allow",
            "actions": ["CREATE"],
            "resource_types": ["inventory"],
            "constraints": {"attributes": {"object_type": CIRCUIT_GROUP_TOKEN}},
            "subjects": [format!("user:{user}")],
            "resources": [],
            "enabled": true
        }),
    )
    .await?;
    assert!(
        !refused.is_success(),
        "an object_type-discriminated circuits.circuitgroup policy is not publicly authorable: \
         {refused}"
    );
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_allow(
            user,
            &format!("pip368 circuit group create {user}"),
            &["CREATE"],
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The payload names a tenant the caller may not read: the create is refused
    // and stores nothing, because the reference itself is a read decision.
    let refused_name = format!("cg-tenant-denied-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({
            "name": refused_name,
            "slug": refused_name,
            "tenant_id": tenant.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable tenant reference is refused: {body}"
    );
    assert_eq!(
        groups_named(&pool, &refused_name).await?,
        0,
        "a refused create stores no row"
    );

    // Without a tenant reference the same create grant suffices: create requires
    // no group Read and no resource-level Inventory read.
    let plain_name = format!("cg-plain-{suffix}");
    let (status, created) = request(
        &harness.app,
        &cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({"name": plain_name, "slug": plain_name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "the coarse create: {created}");
    assert_eq!(
        response_keys(&created),
        CIRCUIT_GROUP_KEYS.to_vec(),
        "the create response is the stored circuit-group DTO: {created}"
    );
    assert!(created["tenant_id"].is_null());
    assert!(
        created["custom_fields"].is_object(),
        "the create response carries the masked view: {created}"
    );

    // A duplicate name reaches the schema's own unique constraint and is reported
    // as the canonical classified conflict.
    let (status, duplicate) = request(
        &harness.app,
        &cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({"name": plain_name, "slug": format!("{plain_name}-2")})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a duplicate name is a classified conflict: {duplicate}"
    );
    assert_eq!(groups_named(&pool, &plain_name).await?, 1);

    // The reference's own read grant is what admits it, independently of create.
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit group tenant read {user}"),
            "allow",
            "READ",
            tenant,
        ),
    )
    .await?;
    let with_tenant = format!("cg-with-tenant-{suffix}");
    let (status, created) = request(
        &harness.app,
        &cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({
            "name": with_tenant,
            "slug": with_tenant,
            "tenant_id": tenant.to_string(),
            "description": "created with tenant",
            "comments": "created comments"
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "the readable tenant reference is attached: {created}"
    );
    let created_id = Uuid::parse_str(created["id"].as_str().ok_or("circuit group id")?)?;
    assert_eq!(created["tenant_id"], json!(tenant.to_string()));
    let stored = group_scalars(&pool, created_id).await?;
    assert_eq!(
        (stored.0.as_str(), stored.2.as_str(), stored.3.as_str()),
        (
            with_tenant.as_str(),
            "created with tenant",
            "created comments"
        ),
        "the response is the stored row, not an echo"
    );
    assert_eq!(stored.4, Some(tenant));

    // A tenant that does not exist is the reference's own validation refusal.
    let missing_name = format!("cg-missing-tenant-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({
            "name": missing_name,
            "slug": missing_name,
            "tenant_id": Uuid::now_v7().to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a missing tenant is a validation refusal: {body}"
    );
    assert_eq!(groups_named(&pool, &missing_name).await?, 0);

    // A typed class create grant, seeded directly because the class is coarse,
    // admits the same writer with no resource-level Inventory policy at all.
    let (class_user, class_username) =
        seed_restricted_user(&pool, "pip368-cg-class-create").await?;
    typed_policy(
        &pool,
        class_user,
        &format!("pip368 circuit group class create {class_user}"),
        "allow",
        "CREATE",
        CIRCUIT_GROUP_TOKEN,
    )
    .await?;
    let class_cookie = login(&harness.app, &class_username).await?;
    let class_name = format!("cg-class-{suffix}");
    let (status, class_created) = request(
        &harness.app,
        &class_cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({"name": class_name, "slug": class_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "a typed class create grant admits the writer: {class_created}"
    );

    // No create grant stores nothing.
    let (none_user, none_username) = seed_restricted_user(&pool, "pip368-cg-no-create").await?;
    let _ = none_user;
    let none_cookie = login(&harness.app, &none_username).await?;
    let denied_name = format!("cg-denied-{suffix}");
    let (status, body) = request(
        &harness.app,
        &none_cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({"name": denied_name, "slug": denied_name})),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a caller with no create grant is refused: {body}"
    );
    assert_eq!(
        groups_named(&pool, &denied_name).await?,
        0,
        "a denied create stores no row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Update and delete are mutation-only decisions on the requested row: no group
/// `Read` is involved, the payload's own columns are the only ones rewritten, and
/// a changed tenant is its own read decision while an unchanged one is not.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_update_and_delete_are_mutation_only() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group_update", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let tenant_a = seed_tenant(&pool, "cg-upd-a").await?;
    let tenant_b = seed_tenant(&pool, "cg-upd-b").await?;

    let original_slug = format!("upd-{suffix}");
    let renamed_slug = format!("upd-renamed-{suffix}");
    let group = seed_group(
        &pool,
        &format!("cg-upd-{suffix}"),
        &original_slug,
        Some(tenant_a),
        "stored description",
        "stored comments",
    )
    .await?;
    // Stored state the request body cannot produce: another owner's tags, the
    // custom-field document and the import watermark.
    let tag_a = seed_tag(&pool, "cg-upd-a").await?;
    let tag_b = seed_tag(&pool, "cg-upd-b").await?;
    sqlx::query(
        "UPDATE circuits_circuitgroup \
         SET tags = ARRAY[$2, $3]::text[], \
             custom_field_data = '{\"note\":\"keep\"}'::jsonb, \
             external_id = 4242, piping_synced_at = '2024-01-02 03:04:05+00' \
         WHERE id = $1",
    )
    .bind(group)
    .bind(tag_a.to_string())
    .bind(tag_b.to_string())
    .execute(&pool)
    .await?;
    let unowned_before = group_unowned_state(&pool, group).await?;
    assert_eq!(
        unowned_before.0,
        vec![tag_a.to_string(), tag_b.to_string()],
        "the fixture's tags are real tag ids"
    );

    let (user, username) = seed_restricted_user(&pool, "pip368-cg-update").await?;
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit group update {user}"),
            "allow",
            "UPDATE",
            group,
        ),
    )
    .await?;
    let cookie = login(&harness.app, &username).await?;

    // The tenant is unchanged, so no tenant read is needed and none is granted.
    let renamed = format!("cg-upd-renamed-{suffix}");
    let (status, updated) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        Some(json!({
            "name": renamed,
            "slug": renamed_slug,
            "description": "updated description",
            "comments": "updated comments",
            "tenant_id": tenant_a.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "a mutation-only update needs no group read: {updated}"
    );
    assert_eq!(
        response_keys(&updated),
        CIRCUIT_GROUP_KEYS.to_vec(),
        "the update response is the stored circuit-group DTO: {updated}"
    );
    let stored = group_scalars(&pool, group).await?;
    assert_eq!(
        (
            stored.0.as_str(),
            stored.1.as_str(),
            stored.2.as_str(),
            stored.3.as_str()
        ),
        (
            renamed.as_str(),
            renamed_slug.as_str(),
            "updated description",
            "updated comments"
        ),
        "the payload columns are the stored ones"
    );
    assert_eq!(stored.4, Some(tenant_a), "an unchanged tenant stays");
    assert_eq!(
        group_unowned_state(&pool, group).await?,
        unowned_before,
        "tags, the custom-field document and the import watermark are not rewritten"
    );

    // A different tenant is its own read decision: refused here, with the stored
    // scalars and the FK unchanged.
    let refused_name = format!("cg-upd-refused-{suffix}");
    let refused_slug = format!("upd-refused-{suffix}");
    let (status, body) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        Some(json!({
            "name": refused_name,
            "slug": refused_slug,
            "tenant_id": tenant_b.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unreadable changed tenant is refused: {body}"
    );
    assert_eq!(
        group_scalars(&pool, group).await?,
        (
            renamed.clone(),
            renamed_slug.clone(),
            "updated description".to_string(),
            "updated comments".to_string(),
            Some(tenant_a)
        ),
        "a refused tenant change preserves every stored scalar and the FK"
    );
    assert_eq!(
        group_unowned_state(&pool, group).await?,
        unowned_before,
        "a refused tenant change writes nothing"
    );

    // The read grant on the new tenant admits the change; the unowned columns are
    // still untouched.
    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit group tenant b read {user}"),
            "allow",
            "READ",
            tenant_b,
        ),
    )
    .await?;
    let (status, moved) = request(
        &harness.app,
        &cookie,
        "PUT",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        Some(json!({
            "name": refused_name,
            "slug": refused_slug,
            "tenant_id": tenant_b.to_string()
        })),
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "the readable tenant is attached: {moved}"
    );
    assert_eq!(moved["tenant_id"], json!(tenant_b.to_string()));
    assert_eq!(
        group_unowned_state(&pool, group).await?,
        unowned_before,
        "the tenant change rewrites no unowned column"
    );

    // Delete is its own decision: without it the row survives, with it the delete
    // needs no group read.
    let (status, body) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "update authority is not delete authority: {body}"
    );
    assert_eq!(groups_named(&pool, &refused_name).await?, 1);

    publish_policy(
        &harness.app,
        &harness.cookie,
        inventory_scoped(
            user,
            &format!("pip368 circuit group delete {user}"),
            "allow",
            "DELETE",
            group,
        ),
    )
    .await?;
    let (status, body) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "a mutation-only delete needs no group read: {body}"
    );
    assert_eq!(groups_named(&pool, &refused_name).await?, 0);
    // The authorized missing row keeps its existing answer.
    let (status, body) = request(
        &harness.app,
        &cookie,
        "DELETE",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "an authorized delete of a missing row keeps the missing answer: {body}"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// The bulk route keeps its per-item contract: every item runs the canonical
/// writer in its own transaction, so a conflict or an invalid item reports its own
/// outcome while an allowed sibling keeps its committed row.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_bulk_is_per_item_not_atomic() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group_bulk", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let existing = format!("cg-bulk-existing-{suffix}");
    let _existing = seed_group(
        &pool,
        &existing,
        &format!("bulk-existing-{suffix}"),
        None,
        "",
        "",
    )
    .await?;

    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        &format!("{CIRCUIT_GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": format!("cg-bulk-ok-{suffix}"), "slug": format!("bulk-ok-{suffix}")},
            {"name": existing, "slug": format!("bulk-duplicate-{suffix}")},
            {"name": "", "slug": format!("bulk-invalid-{suffix}")}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the bulk answer: {body}");
    let created = body["created"].as_array().ok_or("created array")?;
    let errors = body["errors"].as_array().ok_or("errors array")?;
    assert_eq!(created.len(), 1, "only the valid item is created: {body}");
    assert_eq!(
        errors.len(),
        2,
        "the conflict and the invalid item report: {body}"
    );
    assert_eq!(
        response_keys(&created[0]),
        CIRCUIT_GROUP_KEYS.to_vec(),
        "the bulk echo is the stored circuit-group DTO: {}",
        created[0]
    );
    assert_eq!(
        groups_named(&pool, &format!("cg-bulk-ok-{suffix}")).await?,
        1,
        "the allowed sibling is committed"
    );
    assert_eq!(
        groups_named(&pool, &existing).await?,
        1,
        "the conflicting item stores nothing beside the stored row"
    );
    assert_eq!(
        groups_named(&pool, &format!("cg-bulk-invalid-{suffix}")).await?,
        0
    );

    // Denial is per item too: a caller with no create grant gets one error per
    // item and no row.
    let (denied_user, denied_username) = seed_restricted_user(&pool, "pip368-cg-bulk-deny").await?;
    let _ = denied_user;
    let denied_cookie = login(&harness.app, &denied_username).await?;
    let denied_a = format!("cg-bulk-denied-a-{suffix}");
    let denied_b = format!("cg-bulk-denied-b-{suffix}");
    let (status, body) = request(
        &harness.app,
        &denied_cookie,
        "POST",
        &format!("{CIRCUIT_GROUPS}/bulk"),
        Some(json!({"items": [
            {"name": denied_a, "slug": denied_a},
            {"name": denied_b, "slug": denied_b}
        ]})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the denied bulk answer: {body}");
    assert_eq!(
        body["created"].as_array().map(Vec::len),
        Some(0),
        "no item is created without create authority: {body}"
    );
    assert_eq!(
        body["errors"].as_array().map(Vec::len),
        Some(2),
        "every denied item reports its own outcome: {body}"
    );
    assert_eq!(groups_named(&pool, &denied_a).await?, 0);
    assert_eq!(groups_named(&pool, &denied_b).await?, 0);

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// `CircuitGroup` exposes `custom_fields`, so every writer response is the stored
/// row with the canonical masked view, and deleting the group retires its own
/// secret consumer through the owning lifecycle.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_write_responses_mask_and_delete_retires_secret() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group_write_cf", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let secret_field = format!("cg_w_secret_{suffix}");
    let note_field = format!("cg_w_note_{suffix}");
    create_group_field(&harness, &secret_field, true).await?;
    create_group_field(&harness, &note_field, false).await?;

    let name = format!("cg-mask-{suffix}");
    let (status, created) = request(
        &harness.app,
        &harness.cookie,
        "POST",
        CIRCUIT_GROUPS,
        Some(json!({"name": name, "slug": name})),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "the create: {created}");
    let id = Uuid::parse_str(created["id"].as_str().ok_or("circuit group id")?)?;
    let create_fields = created["custom_fields"]
        .as_object()
        .ok_or("masked custom fields object")?;
    assert!(
        create_fields.contains_key(&secret_field) && create_fields.contains_key(&note_field),
        "the create response materialises the declared fields: {created}"
    );
    assert_eq!(
        create_fields[&secret_field],
        Value::Null,
        "a stored row with no value carries a null masked value: {created}"
    );
    assert_eq!(
        create_fields[&note_field],
        Value::Null,
        "the create response is the masked view, not the stored document: {created}"
    );

    sqlx::query("UPDATE circuits_circuitgroup SET custom_field_data = $2 WHERE id = $1")
        .bind(id)
        .bind(json!({note_field.clone(): "stored-note"}))
        .execute(&pool)
        .await?;
    bind_group_secret(&harness.state, id, &secret_field).await?;

    let renamed = format!("cg-mask-renamed-{suffix}");
    let (status, updated) = request(
        &harness.app,
        &harness.cookie,
        "PUT",
        &format!("{CIRCUIT_GROUPS}/{id}"),
        Some(json!({"name": renamed, "slug": renamed, "comments": "renamed"})),
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "the masked update: {updated}");
    assert_eq!(
        updated["custom_fields"][&secret_field],
        json!("****"),
        "the update response masks the bound secret"
    );
    assert_eq!(updated["custom_fields"][&note_field], json!("stored-note"));
    assert!(
        !updated
            .to_string()
            .contains("circuit-group-secret-cleartext"),
        "the update body carries no cleartext"
    );
    let stored: Value =
        sqlx::query_scalar("SELECT custom_field_data FROM circuits_circuitgroup WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        stored[&note_field],
        json!("stored-note"),
        "an update without a custom-field payload keeps the stored document"
    );
    assert!(
        !stored
            .to_string()
            .contains("circuit-group-secret-cleartext"),
        "the secret cleartext never enters the JSONB column"
    );

    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{CIRCUIT_GROUPS}/{id}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "the group delete: {body}");
    let bindings: i64 =
        sqlx::query_scalar("SELECT count(*) FROM secret_usage_binding WHERE consumer_id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        bindings, 0,
        "the group's own secret consumer is retired with the row"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}

/// Deleting a group removes its own membership rows through the schema's declared
/// deferred `ON DELETE CASCADE`; the application detaches and cascades nothing
/// itself, and the member circuit survives.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn circuit_group_delete_cascades_own_memberships_only() -> TestResult {
    let harness = isolated_app::harness("pip368_circuit_group_delete", 8).await?;
    let pool = harness.state.db_pool.clone();
    let suffix = unique_suffix();
    let group = seed_group(
        &pool,
        &format!("cg-del-{suffix}"),
        &format!("del-{suffix}"),
        None,
        "",
        "",
    )
    .await?;
    let member = seed_circuit_member(&pool, &suffix).await?;
    let _assignment = seed_membership(&pool, group, member).await?;

    let (status, body) = request(
        &harness.app,
        &harness.cookie,
        "DELETE",
        &format!("{CIRCUIT_GROUPS}/{group}"),
        None,
    )
    .await?;
    assert_eq!(status, StatusCode::NO_CONTENT, "the group delete: {body}");
    let memberships: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM circuits_circuitgroupassignment WHERE group_id = $1",
    )
    .bind(group)
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        memberships, 0,
        "the group's own membership rows are removed by the schema cascade"
    );
    let gone: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM circuits_circuitgroup WHERE id = $1")
            .bind(group)
            .fetch_optional(&pool)
            .await?;
    assert!(gone.is_none(), "the group row is gone");
    let member_survives: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM circuits_circuit WHERE id = $1")
            .bind(member)
            .fetch_optional(&pool)
            .await?;
    assert_eq!(
        member_survives,
        Some(member),
        "the member circuit is not deleted with the group"
    );

    isolated_app::shutdown(harness).await?;
    Ok(())
}
