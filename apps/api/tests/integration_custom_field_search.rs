//! Portal search over the two Custom Fields catalogs.
//!
//! The definition catalog and the choice-set catalog are named settings: an
//! operator addresses one by its own name/label, never by the values it types
//! into inventory. These cases prove the boundary rather than the SQL text — a
//! term that appears only in a definition's description, default value or
//! validation pattern, or only in a choice set's choice values, must not admit
//! the record, while the identity the catalog list displays must.
//!
//! Run with: `cargo test --test integration_custom_field_search -- --ignored`

mod common;

use axum::{Router, http::StatusCode};
use common::{TEST_ADMIN_PASSWORD, TEST_ADMIN_USERNAME, request, request_with_auth};
use serde_json::{Value, json};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const DEFINITION_RECORD_TYPE: &str = "integrations.custom_field";
const CHOICE_SET_RECORD_TYPE: &str = "integrations.custom_field_choice_set";

/// One page of the integrations category: its items and its post-window total.
async fn integrations_page(
    app: &Router,
    query: &str,
    extra: &[(&str, &str)],
    cookie: &str,
) -> TestResult<(Vec<Value>, i64)> {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query);
    params.append_pair("categories", "integrations");
    for (key, value) in extra {
        params.append_pair(key, value);
    }
    let path = format!("/api/v1/search?{}", params.finish());
    let (status, body) = request(app, "GET", &path, None, Some(cookie)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    let body: Value = serde_json::from_slice(&body)?;
    Ok(split_integrations(&body))
}

/// The integrations page of a search envelope, or nothing when the category is
/// absent (a denied provider is omitted, never reported as empty).
fn split_integrations(body: &Value) -> (Vec<Value>, i64) {
    let Some(entry) = body["categories"].as_array().and_then(|entries| {
        entries
            .iter()
            .find(|entry| entry["category"] == "integrations")
    }) else {
        return (Vec::new(), 0);
    };
    (
        entry["items"].as_array().cloned().unwrap_or_default(),
        entry["total"].as_i64().unwrap_or_default(),
    )
}

fn record_ids(items: &[Value], record_type: &str) -> Vec<String> {
    items
        .iter()
        .filter(|item| item["identity"]["record_type"] == record_type)
        .filter_map(|item| item["identity"]["record_id"].as_str())
        .map(str::to_owned)
        .collect()
}

async fn login(app: &Router) -> TestResult<String> {
    common::login_and_get_cookie(app, TEST_ADMIN_USERNAME, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "admin login failed".into())
}

/// Create one signed-in operator. `resources` is the Inventory allow policy's
/// resource patterns (`None` grants no Inventory read at all); `constraints`
/// narrows the rows that policy reaches without narrowing its collection scope.
async fn create_operator(
    pool: &sqlx::PgPool,
    app: &Router,
    id: Uuid,
    resources: Option<Value>,
    constraints: Option<Value>,
) -> TestResult<String> {
    let name = format!("cf-search-{}", common::unique_suffix());
    sqlx::query(
        "INSERT INTO identity_user (id,username,email,status,auth_source) \
         VALUES ($1,$2,$3,'active','local')",
    )
    .bind(id)
    .bind(&name)
    .bind(format!("{name}@test.local"))
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO auth_user_credential (user_id,password_hash,password_changed_at) \
         SELECT $1,c.password_hash,now() FROM auth_user_credential c \
         JOIN identity_user u ON u.id=c.user_id WHERE u.username=$2",
    )
    .bind(id)
    .bind(TEST_ADMIN_USERNAME)
    .execute(pool)
    .await?;
    if let Some(resources) = resources {
        let subject = json!([format!("user:{id}")]);
        sqlx::query(
            "INSERT INTO rbac_policy (name,effect,actions,resource_types,constraints,subjects,resources) \
             VALUES ($1,'allow','[\"READ\"]','[\"INVENTORY\"]',$2,$3,$4)",
        )
        .bind(format!("{name}-inventory"))
        .bind(constraints)
        .bind(&subject)
        .bind(resources)
        .execute(pool)
        .await?;
    }
    common::login_and_get_cookie(app, &name, TEST_ADMIN_PASSWORD)
        .await
        .ok_or_else(|| "scoped login failed".into())
}

/// Operator whose only Inventory authority is an allow with `grants` as its
/// resource patterns; `None` grants no Inventory read at all.
async fn scoped_operator(
    pool: &sqlx::PgPool,
    app: &Router,
    grants: Option<&[String]>,
) -> TestResult<String> {
    let resources = grants.map(|grants| json!(grants));
    create_operator(pool, app, Uuid::now_v7(), resources, None).await
}

/// The catalog list's own gate, used as the authority reference for search.
async fn definition_list_status(
    app: &Router,
    search: &str,
    cookie: &str,
) -> TestResult<StatusCode> {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("limit", "10");
    params.append_pair("offset", "0");
    params.append_pair("search", search);
    let path = format!("/api/v1/custom-fields?{}", params.finish());
    let (status, _) = request(app, "GET", &path, None, Some(cookie)).await?;
    Ok(status)
}

/// The catalog list's gate for a bearer-token caller.
async fn definition_list_status_with_bearer(
    app: &Router,
    search: &str,
    bearer: &str,
) -> TestResult<StatusCode> {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("limit", "10");
    params.append_pair("offset", "0");
    params.append_pair("search", search);
    let path = format!("/api/v1/custom-fields?{}", params.finish());
    let (status, _) = request_with_auth(app, "GET", &path, None, None, Some(bearer)).await?;
    Ok(status)
}

/// Definition ids the catalog list returns for one search term.
async fn definition_list_ids(app: &Router, search: &str, cookie: &str) -> TestResult<Vec<String>> {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("limit", "50");
    params.append_pair("offset", "0");
    params.append_pair("search", search);
    let path = format!("/api/v1/custom-fields?{}", params.finish());
    let (status, body) = request(app, "GET", &path, None, Some(cookie)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    let body: Value = serde_json::from_slice(&body)?;
    let mut ids = body["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    ids.sort();
    Ok(ids)
}

/// Personal API token whose only Inventory authority is the `inventory:<id>` row
/// ceiling; the collection gate is unchanged.
async fn inventory_scoped_token(app: &Router, cookie: &str, pattern: &str) -> TestResult<String> {
    let payload = json!({
        "name": format!("cf-search-{}", common::unique_suffix()),
        "scopes": [{
            "action": "read",
            "resource_type": "inventory",
            "resource_pattern": pattern,
        }],
    });
    let (status, body) = request(
        app,
        "POST",
        "/api/v1/user/settings/api-tokens",
        Some(&payload.to_string()),
        Some(cookie),
    )
    .await?;
    assert_eq!(status, StatusCode::CREATED, "token creation");
    let body: Value = serde_json::from_slice(&body)?;
    Ok(body["token_value"]
        .as_str()
        .ok_or("token value")?
        .to_owned())
}

/// Same integrations query sent with a bearer token instead of a session.
async fn integrations_page_with_bearer(
    app: &Router,
    query: &str,
    bearer: &str,
) -> TestResult<(Vec<Value>, i64)> {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query);
    params.append_pair("categories", "integrations");
    let path = format!("/api/v1/search?{}", params.finish());
    let (status, body) = request_with_auth(app, "GET", &path, None, None, Some(bearer)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    let body: Value = serde_json::from_slice(&body)?;
    Ok(split_integrations(&body))
}

/// True when the search envelope carries no integrations category at all.
async fn integrations_category_absent(app: &Router, query: &str, cookie: &str) -> TestResult {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", query);
    params.append_pair("categories", "integrations");
    let path = format!("/api/v1/search?{}", params.finish());
    let (status, body) = request(app, "GET", &path, None, Some(cookie)).await?;
    assert_eq!(status, StatusCode::OK, "GET {path}");
    let body: Value = serde_json::from_slice(&body)?;
    let categories = body["categories"].as_array().cloned().unwrap_or_default();
    assert!(
        !categories
            .iter()
            .any(|entry| entry["category"] == "integrations"),
        "a denied catalog has no integrations category: {body}"
    );
    Ok(())
}

/// Insert one definition with every field the search must keep out populated.
async fn insert_definition(
    pool: &sqlx::PgPool,
    name: &str,
    label: &str,
    group_name: &str,
    description: &str,
    default_value: Value,
    validation_regex: &str,
) -> TestResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO custom_field
            (name, label, group_name, description, default_value, validation_regex)
        VALUES ($1, $2, $3, $4, $5, $6)
        RETURNING id
        "#,
    )
    .bind(name)
    .bind(label)
    .bind(group_name)
    .bind(description)
    .bind(default_value)
    .bind(validation_regex)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// Insert one choice set whose choice values carry a marker no search may match.
async fn insert_choice_set(
    pool: &sqlx::PgPool,
    name: &str,
    description: &str,
    choices: Value,
) -> TestResult<Uuid> {
    let id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO custom_field_choice_set (name, description, extra_choices)
        VALUES ($1, $2, $3)
        RETURNING id
        "#,
    )
    .bind(name)
    .bind(description)
    .bind(choices)
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// A definition is reachable by its own name, label and group, and by nothing
/// the catalog list does not display.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn custom_field_definition_search_uses_only_its_displayed_identity() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let name_marker = format!("cf{suffix}");
    let label_marker = format!("label{suffix}");
    let group_marker = format!("group{suffix}");
    let hidden_description = format!("hiddendesc{suffix}");
    let hidden_default = format!("hiddendefault{suffix}");
    let hidden_regex = format!("hiddenregex{suffix}");

    let definition = insert_definition(
        &pool,
        &name_marker,
        &format!("Ticket {label_marker}"),
        &format!("Scope {group_marker}"),
        &format!("{hidden_description} only"),
        json!(hidden_default),
        &format!("^{hidden_regex}$"),
    )
    .await?;
    let definition_id = definition.to_string();

    for (field, term) in [
        ("name", &name_marker),
        ("label", &label_marker),
        ("group", &group_marker),
    ] {
        let (items, total) = integrations_page(&app, term, &[], &cookie).await?;
        assert_eq!(total, 1, "{field} term must count exactly its definition");
        assert_eq!(
            record_ids(&items, DEFINITION_RECORD_TYPE),
            vec![definition_id.clone()],
            "{field} term must find the definition"
        );
        assert_eq!(
            items[0]["destination"]["section"],
            "integrations.custom-fields"
        );
        // The hit is a label-only record: the client seeds the catalog list with
        // it and opens no editor.
        assert_eq!(
            items[0]["identity"]["label"],
            format!("Ticket {label_marker}")
        );
    }

    for term in [&hidden_description, &hidden_default, &hidden_regex] {
        let (items, total) = integrations_page(&app, term, &[], &cookie).await?;
        assert_eq!(
            total, 0,
            "unapproved definition field must not admit a record"
        );
        assert!(!record_ids(&items, DEFINITION_RECORD_TYPE).contains(&definition_id));
    }

    Ok(())
}

/// A choice set is reachable by its own name and description; its choice values
/// are never a match source, and the reported total is the whole match set
/// rather than the returned window.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn custom_field_choice_set_search_ignores_choice_values_and_counts_the_match_set()
-> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let scope_marker = format!("scope{suffix}");
    let choice_value = format!("choicevalue{suffix}");

    let first = insert_choice_set(&pool, &format!("{scope_marker} primary"), "", json!([])).await?;
    let second = insert_choice_set(
        &pool,
        &format!("{scope_marker} secondary"),
        &format!("Second {scope_marker} set"),
        json!([]),
    )
    .await?;
    // The marker exists only inside the choice values of this set.
    let value_only = insert_choice_set(
        &pool,
        &format!("unrelated{suffix}"),
        "",
        json!([{ "value": choice_value.clone(), "label": choice_value.clone() }]),
    )
    .await?;

    let (first_items, total) =
        integrations_page(&app, &scope_marker, &[("limit", "1")], &cookie).await?;
    assert_eq!(
        total, 2,
        "total is the whole match set, not the page window"
    );
    assert_eq!(first_items.len(), 1, "limit bounds the returned window");
    assert_eq!(
        first_items[0]["destination"]["section"],
        "integrations.custom-field-choice-sets"
    );
    let first_page = record_ids(&first_items, CHOICE_SET_RECORD_TYPE);
    assert!(first_page.contains(&first.to_string()) || first_page.contains(&second.to_string()));

    let (second_items, total) = integrations_page(
        &app,
        &scope_marker,
        &[("limit", "1"), ("offset", "1")],
        &cookie,
    )
    .await?;
    assert_eq!(total, 2, "the offset page keeps the same total");
    assert_eq!(
        second_items.len(),
        1,
        "the offset page returns exactly one row"
    );
    let second_page = record_ids(&second_items, CHOICE_SET_RECORD_TYPE);
    assert_ne!(first_page, second_page, "offset must move the window");

    let (items, total) = integrations_page(&app, &choice_value, &[], &cookie).await?;
    assert_eq!(total, 0, "a choice value is not a searchable field");
    assert!(!record_ids(&items, CHOICE_SET_RECORD_TYPE).contains(&value_only.to_string()));

    for item in first_items.iter().chain(second_items.iter()) {
        for matched in item["matches"].as_array().cloned().unwrap_or_default() {
            assert_ne!(
                matched["value"], choice_value,
                "no match snippet may quote a choice value"
            );
        }
    }

    Ok(())
}

/// The catalog sources use the list's own collection-wide `READ INVENTORY` gate.
///
/// A caller with no Inventory read sees no integrations category and is refused
/// by the catalog list; a caller holding only an object-scoped Inventory grant
/// is refused too, because that grant is a capability on one object and never a
/// catalog read.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn custom_field_catalog_requires_the_collection_wide_inventory_read() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let admin_cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let marker = format!("authz{suffix}");
    let definition = insert_definition(
        &pool,
        &format!("cf{suffix}"),
        &format!("Auth {marker}"),
        "",
        "",
        Value::Null,
        "",
    )
    .await?;

    // Control: the collection-wide reader reaches the record through both
    // surfaces, so the denials below are about authority, not missing data.
    assert_eq!(
        definition_list_status(&app, &marker, &admin_cookie).await?,
        StatusCode::OK
    );
    let (items, total) = integrations_page(&app, &marker, &[], &admin_cookie).await?;
    assert_eq!(total, 1, "the authorized catalog count");
    assert_eq!(
        record_ids(&items, DEFINITION_RECORD_TYPE),
        vec![definition.to_string()]
    );

    // No Inventory read at all.
    let unread_cookie = scoped_operator(&pool, &app, None).await?;
    assert_eq!(
        definition_list_status(&app, &marker, &unread_cookie).await?,
        StatusCode::FORBIDDEN,
        "the catalog list is the authority reference"
    );
    integrations_category_absent(&app, &marker, &unread_cookie).await?;

    // An object-scoped grant cannot be promoted to the catalog collection.
    let row_grant = format!("inventory:{}", Uuid::now_v7());
    let row_cookie = scoped_operator(&pool, &app, Some(&[row_grant])).await?;
    assert_eq!(
        definition_list_status(&app, &marker, &row_cookie).await?,
        StatusCode::FORBIDDEN,
        "a row-scoped Inventory grant is not a catalog read"
    );
    integrations_category_absent(&app, &marker, &row_cookie).await?;

    Ok(())
}

/// Search answers exactly the catalog list's rows for the same caller.
///
/// Both surfaces share one authority: the list's collection-wide Inventory gate
/// plus its host-context exclusion. This case pins the equivalence, and records
/// the reachability boundary measured here: a token pinned to one inventory row
/// (and a policy constrained the same way) is already refused by the
/// collection-wide gate, so today no caller reaches the provider with a non-empty
/// host mask. The source still applies the list's own exclusion before its query.
#[tokio::test]
#[ignore = "requires isolated PostgreSQL and Redis"]
async fn custom_field_search_returns_exactly_the_catalog_list_rows() -> TestResult {
    let state = common::build_test_app_state().await?;
    let app = piping_backend::app::build_router(state.clone());
    let pool = state.db_pool.clone();
    let admin_cookie = login(&app).await?;
    let suffix = common::unique_suffix();
    let marker = format!("mask{suffix}");

    // Applies to device hosts only.
    let host_definition = insert_definition(
        &pool,
        &format!("cf{suffix}"),
        &format!("Host {marker}"),
        "",
        "",
        Value::Null,
        "",
    )
    .await?;
    sqlx::query(
        "INSERT INTO custom_field_object_type (custom_field_id, content_type_id) \
         SELECT $1, id FROM inventory_content_type WHERE app_label='dcim' AND model='device'",
    )
    .bind(host_definition)
    .execute(&pool)
    .await?;
    sqlx::query("UPDATE custom_field SET ui_visible='if-set' WHERE id=$1")
        .bind(host_definition)
        .execute(&pool)
        .await?;
    // Applies to no host content type.
    let global_definition = insert_definition(
        &pool,
        &format!("cfb{suffix}"),
        &format!("Global {marker}"),
        "",
        "",
        Value::Null,
        "",
    )
    .await?;

    // Administrator: both surfaces list both definitions.
    let listed = definition_list_ids(&app, &marker, &admin_cookie).await?;
    let mut expected = vec![host_definition.to_string(), global_definition.to_string()];
    expected.sort();
    assert_eq!(
        listed, expected,
        "the catalog list is the reference row set"
    );
    let (items, total) = integrations_page(&app, &marker, &[], &admin_cookie).await?;
    assert_eq!(total, 2, "the authorized catalog count");
    let mut searched = record_ids(&items, DEFINITION_RECORD_TYPE);
    searched.sort();
    assert_eq!(searched, expected, "search returns exactly the listed rows");

    // An attribute-constrained reader keeps the collection gate (200) and sees
    // the same rows on both surfaces: the exclusion never invents a difference.
    let uid = Uuid::now_v7();
    let constrained_cookie = create_operator(
        &pool,
        &app,
        uid,
        Some(json!([])),
        Some(json!({ "attributes": { "subject_id": uid.to_string() } })),
    )
    .await?;
    assert_eq!(
        definition_list_status(&app, &marker, &constrained_cookie).await?,
        StatusCode::OK,
        "the constrained reader keeps the collection-wide catalog read"
    );
    let mut listed = definition_list_ids(&app, &marker, &constrained_cookie).await?;
    listed.sort();
    let (items, total) = integrations_page(&app, &marker, &[], &constrained_cookie).await?;
    assert_eq!(
        total as usize,
        listed.len(),
        "count equals the visible list rows"
    );
    let mut searched = record_ids(&items, DEFINITION_RECORD_TYPE);
    searched.sort();
    assert_eq!(
        searched, listed,
        "search never diverges from the catalog list"
    );

    // Boundary: a token pinned to one inventory row is refused by the same
    // collection gate, so it reaches neither surface. Recorded so a later
    // authority change cannot silently turn that into a partial catalog.
    let operator_cookie =
        create_operator(&pool, &app, Uuid::now_v7(), Some(json!([])), None).await?;
    let pinned = inventory_scoped_token(
        &app,
        &operator_cookie,
        &format!("inventory:{}", Uuid::now_v7()),
    )
    .await?;
    assert_eq!(
        definition_list_status_with_bearer(&app, &marker, &pinned).await?,
        StatusCode::FORBIDDEN,
        "a row-pinned token does not hold the collection-wide catalog read"
    );
    let (items, total) = integrations_page_with_bearer(&app, &marker, &pinned).await?;
    assert_eq!(total, 0, "a denied catalog contributes no count");
    assert!(items.is_empty(), "a denied catalog contributes no rows");

    Ok(())
}
