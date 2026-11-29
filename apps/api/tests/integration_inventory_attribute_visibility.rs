//! Fidelity of the Inventory JSON row-attribute visibility predicate against the
//! real policy engine and the SQL rendering.
//!
//! The engine compares object attributes with exact `serde_json::Value`
//! equality (`conditions.rs`): a missing key differs from a key present with
//! JSON null, and an array compares element by element in order. This file pins
//! the compiler and the `jsonb` rendering to that behavior for component
//! templates (scalar UUID parents) and tags (ordered `object_types` arrays).
mod common;

use piping_inventory_domain::access_control::domain::{
    Action, Policy, PolicyDecision, PolicyEffect, ResourceType, RowFacets,
    compile_typed_inventory_visibility_with_attributes, evaluate_policies_with_metadata,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::visibility_sql::{
    VisibilityColumns, push_visibility_expr,
};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

const TEMPLATE_OBJECT_TYPE: &str = "dcim.consoleporttemplate";

const TEMPLATE_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "id",
    object_type: "'dcim.consoleporttemplate'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: Some("attrs"),
};

/// Mirrors the canonical `TAG_POLICY_ATTRIBUTES` projection in
/// `extras/tag_repository.rs`: the tag scope ordered by `(app_label, model)`,
/// which is the order `Tag::object_types` has when the enforcement site
/// serializes the tag.
const TAG_ATTRIBUTES: &str = "jsonb_build_object('object_types', ARRAY(SELECT s.app_label || '.' || s.model FROM tag_scope_visibility s WHERE s.tag_id = t.id ORDER BY s.app_label, s.model))";

const TAG_COLUMNS: VisibilityColumns = VisibilityColumns {
    id: "t.id",
    object_type: "'extras.tag'",
    role_id: "NULL::text",
    site_id: "NULL::text",
    region_id: "NULL::text",
    tenant_id: "NULL::text",
    platform_id: "NULL::text",
    cluster_id: "NULL::text",
    status: "NULL::text",
    inventory_attributes: Some(TAG_ATTRIBUTES),
};

fn policy(effect: PolicyEffect, constraints: Option<Value>) -> Policy {
    Policy {
        id: Uuid::now_v7(),
        name: "test".into(),
        description: None,
        effect,
        actions: vec![Action::Read],
        resource_types: vec![ResourceType::Inventory],
        constraints,
        subjects: vec![],
        resources: vec!["*".into()],
        enabled: true,
    }
}

fn attribute_row(id: &str, object_type: &str, attributes: Value) -> RowFacets {
    let inventory_attributes = attributes
        .as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    RowFacets {
        id: id.to_string(),
        object_type: Some(object_type.to_string()),
        inventory_attributes,
        ..Default::default()
    }
}

/// The evaluation context the typed enforcement site builds for one row: the
/// persisted row's JSON attributes plus its canonical `object_type`, resource
/// id and the request's subject fields.
fn row_context(row: &RowFacets, object_type: &str) -> Value {
    let mut attributes = serde_json::Map::new();
    attributes.insert(
        "subject_id".into(),
        json!("00000000-0000-7000-8000-0000000000aa"),
    );
    attributes.insert("resource_type".into(), json!("inventory"));
    attributes.insert("resource_id".into(), json!(format!("inventory:{}", row.id)));
    attributes.insert("object_type".into(), json!(object_type));
    for (key, value) in &row.inventory_attributes {
        attributes.insert(key.clone(), value.clone());
    }
    json!({
        "ip": "10.1.2.3",
        "timestamp": "2026-07-13T12:00:00Z",
        "attributes": attributes,
    })
}

fn engine_decision(policies: &[Policy], object_type: &str, row: &RowFacets) -> bool {
    evaluate_policies_with_metadata(
        policies,
        Action::Read,
        ResourceType::Inventory,
        Some(&format!("inventory:{}", row.id)),
        &row_context(row, object_type),
    )
    .decision
        == PolicyDecision::Allow
}

fn template_rows() -> Vec<RowFacets> {
    vec![
        attribute_row(
            "00000000-0000-7000-8000-000000000001",
            TEMPLATE_OBJECT_TYPE,
            json!({"device_type_id": "dt-1", "module_type_id": null}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000002",
            TEMPLATE_OBJECT_TYPE,
            json!({"device_type_id": "dt-1"}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000003",
            TEMPLATE_OBJECT_TYPE,
            json!({"device_type_id": "dt-2", "module_type_id": null}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000004",
            TEMPLATE_OBJECT_TYPE,
            json!({"device_type_id": "dt-1", "module_type_id": "mt-1"}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000005",
            TEMPLATE_OBJECT_TYPE,
            json!({}),
        ),
    ]
}

fn template_cases() -> Vec<Vec<Policy>> {
    let allow_all = || policy(PolicyEffect::Allow, None);
    vec![
        vec![policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {
                "object_type": TEMPLATE_OBJECT_TYPE,
                "device_type_id": "dt-1"
            }})),
        )],
        vec![policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {
                "object_type": TEMPLATE_OBJECT_TYPE,
                "module_type_id": null
            }})),
        )],
        vec![
            allow_all(),
            policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": TEMPLATE_OBJECT_TYPE,
                    "device_type_id": "dt-1"
                }})),
            ),
        ],
        vec![
            allow_all(),
            policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": TEMPLATE_OBJECT_TYPE,
                    "module_type_id": null
                }})),
            ),
        ],
        // A non-string constraint against a string row value can never match;
        // both renderings must agree rather than coerce.
        vec![policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {
                "object_type": TEMPLATE_OBJECT_TYPE,
                "device_type_id": ["dt-1"]
            }})),
        )],
    ]
}

fn compile_template(
    policies: &[Policy],
) -> piping_inventory_domain::access_control::domain::VisibilityPredicate {
    compile_typed_inventory_visibility_with_attributes(
        policies,
        &json!({"ip": "10.1.2.3", "timestamp": "2026-07-13T12:00:00Z"}),
        None,
        TEMPLATE_OBJECT_TYPE,
        &[],
        &["device_type_id", "module_type_id"],
    )
    .expect("declared template attributes are representable")
}

#[test]
fn compiled_template_attributes_match_the_engine_without_a_database() {
    for (case, policies) in template_cases().into_iter().enumerate() {
        let predicate = compile_template(&policies);
        for row in template_rows() {
            assert_eq!(
                predicate.matches(&row),
                engine_decision(&policies, TEMPLATE_OBJECT_TYPE, &row),
                "case {case}, row {}",
                row.id
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn template_attribute_sql_matches_the_engine() {
    let pool = common::build_test_db_pool().await.expect("database");
    let mut conn = pool.acquire().await.expect("connection");
    sqlx::query("CREATE TEMP TABLE template_visibility (id uuid, attrs jsonb)")
        .execute(conn.as_mut())
        .await
        .unwrap();
    for row in template_rows() {
        let attributes = Value::Object(row.inventory_attributes.clone().into_iter().collect());
        sqlx::query("INSERT INTO template_visibility VALUES ($1,$2::jsonb)")
            .bind(Uuid::parse_str(&row.id).unwrap())
            .bind(attributes)
            .execute(conn.as_mut())
            .await
            .unwrap();
    }
    for (case, policies) in template_cases().into_iter().enumerate() {
        let predicate = compile_template(&policies);
        let mut query = QueryBuilder::<Postgres>::new("SELECT id, ");
        push_visibility_expr(&mut query, &predicate, &TEMPLATE_COLUMNS);
        query.push(" AS allowed FROM template_visibility ORDER BY id");
        let results = query.build().fetch_all(conn.as_mut()).await.unwrap();
        for (actual, row) in results.iter().zip(template_rows()) {
            assert_eq!(actual.get::<Uuid, _>("id").to_string(), row.id);
            assert_eq!(
                actual.get::<bool, _>("allowed"),
                engine_decision(&policies, TEMPLATE_OBJECT_TYPE, &row),
                "case {case}, row {}",
                row.id
            );
            assert_eq!(actual.get::<bool, _>("allowed"), predicate.matches(&row));
        }
    }
}

fn tag_rows() -> Vec<RowFacets> {
    vec![
        attribute_row(
            "00000000-0000-7000-8000-000000000011",
            "extras.tag",
            json!({"object_types": ["dcim.device", "extras.tag"]}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000012",
            "extras.tag",
            json!({"object_types": ["extras.tag", "ipam.prefix"]}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000013",
            "extras.tag",
            json!({"object_types": ["dcim.device"]}),
        ),
        attribute_row(
            "00000000-0000-7000-8000-000000000014",
            "extras.tag",
            json!({"object_types": []}),
        ),
    ]
}

/// Persisted tag scopes in canonical `(app_label, model)` order — the order the
/// repository query and the enforcement site both use.
fn tag_scope(id: &str) -> Vec<(&'static str, &'static str)> {
    match id {
        "00000000-0000-7000-8000-000000000011" => {
            vec![("dcim", "device"), ("extras", "tag")]
        }
        "00000000-0000-7000-8000-000000000012" => {
            vec![("extras", "tag"), ("ipam", "prefix")]
        }
        "00000000-0000-7000-8000-000000000013" => vec![("dcim", "device")],
        _ => vec![],
    }
}

fn tag_cases() -> Vec<Vec<Policy>> {
    vec![
        vec![policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {
                "object_type": "extras.tag",
                "object_types": ["dcim.device", "extras.tag"]
            }})),
        )],
        vec![
            policy(PolicyEffect::Allow, None),
            policy(
                PolicyEffect::Deny,
                Some(json!({"attributes": {
                    "object_type": "extras.tag",
                    "object_types": ["extras.tag", "dcim.device"]
                }})),
            ),
        ],
        // The same members in the other order must match no canonical scope.
        vec![policy(
            PolicyEffect::Allow,
            Some(json!({"attributes": {
                "object_type": "extras.tag",
                "object_types": ["ipam.prefix", "extras.tag"]
            }})),
        )],
    ]
}

fn compile_tag(
    policies: &[Policy],
) -> piping_inventory_domain::access_control::domain::VisibilityPredicate {
    compile_typed_inventory_visibility_with_attributes(
        policies,
        &json!({"ip": "10.1.2.3", "timestamp": "2026-07-13T12:00:00Z"}),
        None,
        "extras.tag",
        &[],
        &["object_types"],
    )
    .expect("declared tag scope is representable")
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn inventory_resource_pattern_sql_matches_the_engine() {
    let pool = common::build_test_db_pool().await.expect("database");
    let row = tag_rows().remove(0);
    for pattern in [row.id.clone(), format!("inventory:{}", row.id), "*".into()] {
        for effect in [PolicyEffect::Allow, PolicyEffect::Deny] {
            let mut specific = policy(effect, None);
            specific.resources = vec![pattern.clone()];
            let policies = if effect == PolicyEffect::Deny {
                vec![policy(PolicyEffect::Allow, None), specific]
            } else {
                vec![specific]
            };
            let predicate = compile_tag(&policies);
            let mut query = QueryBuilder::<Postgres>::new("SELECT ");
            push_visibility_expr(&mut query, &predicate, &TAG_COLUMNS);
            query.push(" AS allowed FROM (SELECT ");
            query.push_bind(Uuid::parse_str(&row.id).unwrap());
            query.push("::uuid AS id) t");
            let allowed: bool = query.build().fetch_one(&pool).await.unwrap().get("allowed");
            assert_eq!(
                allowed,
                engine_decision(&policies, "extras.tag", &row),
                "{pattern} {effect:?}"
            );
            assert_eq!(allowed, predicate.matches(&row));
        }
    }
}

#[test]
fn compiled_tag_scope_matches_the_engine_without_a_database() {
    for (case, policies) in tag_cases().into_iter().enumerate() {
        let predicate = compile_tag(&policies);
        for row in tag_rows() {
            assert_eq!(
                predicate.matches(&row),
                engine_decision(&policies, "extras.tag", &row),
                "case {case}, row {}",
                row.id
            );
        }
    }
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn tag_object_types_sql_matches_the_engine_in_canonical_order() {
    let pool = common::build_test_db_pool().await.expect("database");
    let mut conn = pool.acquire().await.expect("connection");
    sqlx::query("CREATE TEMP TABLE tag_visibility (id uuid)")
        .execute(conn.as_mut())
        .await
        .unwrap();
    sqlx::query("CREATE TEMP TABLE tag_scope_visibility (tag_id uuid, app_label text, model text)")
        .execute(conn.as_mut())
        .await
        .unwrap();
    for row in tag_rows() {
        let id = Uuid::parse_str(&row.id).unwrap();
        sqlx::query("INSERT INTO tag_visibility VALUES ($1)")
            .bind(id)
            .execute(conn.as_mut())
            .await
            .unwrap();
        for (app_label, model) in tag_scope(&row.id) {
            sqlx::query("INSERT INTO tag_scope_visibility VALUES ($1,$2,$3)")
                .bind(id)
                .bind(app_label)
                .bind(model)
                .execute(conn.as_mut())
                .await
                .unwrap();
        }
    }
    for (case, policies) in tag_cases().into_iter().enumerate() {
        let predicate = compile_tag(&policies);
        let mut query = QueryBuilder::<Postgres>::new("SELECT t.id, ");
        push_visibility_expr(&mut query, &predicate, &TAG_COLUMNS);
        query.push(" AS allowed FROM tag_visibility t ORDER BY t.id");
        let results = query.build().fetch_all(conn.as_mut()).await.unwrap();
        for (actual, row) in results.iter().zip(tag_rows()) {
            assert_eq!(actual.get::<Uuid, _>("id").to_string(), row.id);
            assert_eq!(
                actual.get::<bool, _>("allowed"),
                engine_decision(&policies, "extras.tag", &row),
                "case {case}, row {}",
                row.id
            );
        }
    }
}
