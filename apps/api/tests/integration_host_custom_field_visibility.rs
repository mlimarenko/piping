//! Fidelity of the host custom-field visibility compiler against Inventory authz.
mod common;

use piping_inventory_domain::access_control::domain::{
    Action, Policy, PolicyDecision, PolicyEffect, ResourceType, RowFacets,
    compile_host_custom_field_visibility, evaluate_policies_with_metadata,
    matches_resource_pattern,
};
use piping_inventory_domain::inventory::infrastructure::persistence::repositories::visibility_sql::{
    VisibilityColumns, push_visibility_expr,
};
use serde_json::{Value, json};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

const A: &str = "00000000-0000-7000-8000-000000000001";
const B: &str = "00000000-0000-7000-8000-000000000002";
const COLS: VisibilityColumns = VisibilityColumns {
    id: "id",
    object_type: "object_type",
    role_id: "role_id",
    site_id: "site_id",
    region_id: "site_id",
    tenant_id: "tenant_id",
    platform_id: "site_id",
    cluster_id: "site_id",
    status: "status",
    inventory_attributes: None,
};

fn policy(effect: PolicyEffect, resources: &[&str], constraints: Option<Value>) -> Policy {
    Policy {
        id: Uuid::now_v7(),
        name: "test".into(),
        description: None,
        effect,
        actions: vec![Action::Read],
        resource_types: vec![ResourceType::Inventory],
        constraints,
        subjects: vec![],
        resources: resources.iter().map(|s| (*s).into()).collect(),
        enabled: true,
    }
}

fn rows() -> Vec<RowFacets> {
    vec![
        RowFacets {
            id: A.into(),
            object_type: Some("dcim.device".into()),
            site_id: Some("site-a".into()),
            role_id: Some("role".into()),
            status: Some("active".into()),
            ..Default::default()
        },
        RowFacets {
            id: B.into(),
            object_type: Some("virtualization.virtualmachine".into()),
            site_id: None,
            role_id: Some("role".into()),
            tenant_id: Some("tenant".into()),
            status: None,
            ..Default::default()
        },
        // A row with no inventory type: an `object_type` constraint never
        // matches it, and under negation it stays visible (NULL three-valued
        // parity between `matches` and SQL).
        RowFacets {
            id: "00000000-0000-7000-8000-000000000003".into(),
            object_type: None,
            site_id: Some("site-a".into()),
            role_id: None,
            tenant_id: None,
            status: None,
            ..Default::default()
        },
    ]
}

fn request() -> Value {
    json!({"attributes": {"subject_id": "user-a", "resource_type": "inventory"}})
}

fn cases() -> Vec<(Vec<Policy>, Option<Vec<String>>)> {
    let allow = || policy(PolicyEffect::Allow, &[], None);
    vec![
        (
            vec![policy(
                PolicyEffect::Allow,
                &[],
                Some(json!({"attributes":{"site_id":null}})),
            )],
            None,
        ),
        (
            vec![policy(
                PolicyEffect::Allow,
                &[],
                Some(json!({"attributes":{"site_id":1}})),
            )],
            None,
        ),
        (
            vec![policy(
                PolicyEffect::Allow,
                &[],
                Some(json!({"attributes":{"cluster_id":null}})),
            )],
            None,
        ),
        (
            vec![policy(
                PolicyEffect::Allow,
                &[A],
                Some(json!({"attributes":{"subject_id":"user-a","resource_type":"inventory"}})),
            )],
            None,
        ),
        (
            vec![policy(PolicyEffect::Allow, &["inventory:*2"], None)],
            None,
        ),
        (
            vec![
                allow(),
                policy(
                    PolicyEffect::Deny,
                    &[],
                    Some(
                        json!({"or":[{"attributes":{"site_id":null}},{"and":[{"attributes":{"status":"active"}},{"attributes":{"tenant_id":"tenant"}}]}]}),
                    ),
                ),
            ],
            None,
        ),
        (
            vec![policy(
                PolicyEffect::Allow,
                &[],
                Some(json!({"attributes":{"object_type":"dcim.device"}})),
            )],
            None,
        ),
        // Deny typed VM: device rows and rows without an inventory type stay
        // visible (the deny can only match a VM).
        (
            vec![
                allow(),
                policy(
                    PolicyEffect::Deny,
                    &[],
                    Some(json!({"attributes":{"object_type":"virtualization.virtualmachine"}})),
                ),
            ],
            None,
        ),
        // Deny typed device: the NULL-object_type row must stay visible (the
        // NULL-faithful negation case).
        (
            vec![
                allow(),
                policy(
                    PolicyEffect::Deny,
                    &[],
                    Some(json!({"attributes":{"object_type":"dcim.device"}})),
                ),
            ],
            None,
        ),
        // A non-string discriminator can never equal a row's type.
        (
            vec![policy(
                PolicyEffect::Allow,
                &[],
                Some(json!({"attributes":{"object_type":null}})),
            )],
            None,
        ),
        (vec![allow()], Some(vec![format!("inventory:{A}")])),
        (
            vec![
                allow(),
                policy(
                    PolicyEffect::Deny,
                    &[],
                    Some(json!({"attributes":{"object_type":"ipam.fhrpgroup","protocol":"vrrp"}})),
                ),
            ],
            None,
        ),
        (
            vec![
                allow(),
                policy(
                    PolicyEffect::Allow,
                    &[],
                    Some(
                        json!({"attributes":{"object_type":"dcim.interfacetemplate","device_type_id":"dt1"}}),
                    ),
                ),
            ],
            None,
        ),
        (vec![allow()], Some(vec![B.into()])),
        (vec![allow()], Some(vec![])),
        (
            vec![policy(
                PolicyEffect::Allow,
                &[],
                Some(json!({"attributes":{"resource_id":format!("inventory:{A}")}})),
            )],
            None,
        ),
    ]
}

fn engine(policies: &[Policy], row: &RowFacets, scopes: Option<&[String]>) -> bool {
    let resource = format!("inventory:{}", row.id);
    let mut context = request();
    let attrs = context["attributes"].as_object_mut().unwrap();
    attrs.insert("resource_id".into(), json!(resource));
    if let Some(object_type) = &row.object_type {
        attrs.insert("object_type".into(), json!(object_type));
    }
    attrs.insert("site_id".into(), json!(row.site_id));
    attrs.insert("role_id".into(), json!(row.role_id));
    attrs.insert("tenant_id".into(), json!(row.tenant_id));
    attrs.insert("status".into(), json!(row.status));
    let ceiling = scopes.is_none_or(|patterns| {
        patterns.iter().any(|pattern| {
            let pattern = pattern.trim();
            pattern.is_empty() || matches_resource_pattern(pattern, &resource)
        })
    });
    ceiling
        && evaluate_policies_with_metadata(
            policies,
            Action::Read,
            ResourceType::Inventory,
            Some(&resource),
            &context,
        )
        .decision
            == PolicyDecision::Allow
}

#[test]
fn compiler_matches_inventory_engine_and_scoped_ceiling() {
    for (case, (policies, scopes)) in cases().into_iter().enumerate() {
        let compiled =
            compile_host_custom_field_visibility(&policies, &request(), scopes.as_deref()).unwrap();
        for row in rows() {
            assert_eq!(
                compiled.matches(&row),
                engine(&policies, &row, scopes.as_deref()),
                "case {case}, row {}",
                row.id
            );
        }
    }
    let deny = policy(PolicyEffect::Deny, &["re:inventory:.*"], None);
    assert!(
        compile_host_custom_field_visibility(
            &[policy(PolicyEffect::Allow, &[], None), deny],
            &request(),
            None
        )
        .is_err()
    );
    assert!(
        compile_host_custom_field_visibility(
            &[policy(PolicyEffect::Allow, &["re:inventory:.*"], None)],
            &request(),
            None
        )
        .is_err()
    );
    assert!(
        compile_host_custom_field_visibility(
            &[policy(PolicyEffect::Allow, &[], None)],
            &request(),
            Some(&["re:inventory:.*".to_owned()]),
        )
        .is_err()
    );
    // `re:` resource patterns stay fail-closed even when the constraint itself
    // is a representable typed discriminator. The SQL renderer can emit POSIX
    // regex, but Rust-vs-POSIX parity is unproven, so the compiler must refuse.
    assert!(
        compile_host_custom_field_visibility(
            &[
                policy(PolicyEffect::Allow, &[], None),
                policy(
                    PolicyEffect::Deny,
                    &["re:.*"],
                    Some(json!({"attributes":{"object_type":"dcim.device"}})),
                ),
            ],
            &request(),
            None,
        )
        .is_err()
    );
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn mixed_kind_case_never_treats_an_unknown_kind_as_a_vm() {
    let pool = common::build_test_db_pool().await.expect("database");
    let mut conn = pool.acquire().await.expect("connection");
    sqlx::query(
        "CREATE TEMP TABLE host_kind_vis (id uuid, kind text, site_id text, role_id text, tenant_id text, status text)",
    )
    .execute(conn.as_mut())
    .await
    .unwrap();
    let device_id = Uuid::parse_str(A).unwrap();
    let vm_id = Uuid::parse_str(B).unwrap();
    let unknown_id = Uuid::nil();
    for (id, kind) in [
        (device_id, "device"),
        (vm_id, "virtual_machine"),
        (unknown_id, "unknown"),
    ] {
        sqlx::query("INSERT INTO host_kind_vis VALUES ($1,$2,NULL,NULL,NULL,NULL)")
            .bind(id)
            .bind(kind)
            .execute(conn.as_mut())
            .await
            .unwrap();
    }
    let policies = [policy(
        PolicyEffect::Allow,
        &[],
        Some(json!({"attributes":{"object_type":"dcim.device"}})),
    )];
    let predicate = compile_host_custom_field_visibility(&policies, &request(), None).unwrap();
    let columns = VisibilityColumns {
        id: "id",
        object_type: "CASE kind WHEN 'device' THEN 'dcim.device' WHEN 'virtual_machine' THEN 'virtualization.virtualmachine' ELSE NULL END",
        role_id: "role_id",
        site_id: "site_id",
        region_id: "site_id",
        tenant_id: "tenant_id",
        platform_id: "site_id",
        cluster_id: "site_id",
        status: "status",
        inventory_attributes: None,
    };
    let mut query = QueryBuilder::<Postgres>::new("SELECT id, ");
    push_visibility_expr(&mut query, &predicate, &columns);
    query.push(" AS allowed FROM host_kind_vis ORDER BY id");
    let rows = query.build().fetch_all(conn.as_mut()).await.unwrap();
    for row in rows {
        let id: Uuid = row.get("id");
        let allowed: bool = row.get("allowed");
        assert_eq!(
            allowed,
            id == device_id,
            "only the device row may match the device discriminator"
        );
    }
}

#[tokio::test]
#[ignore = "requires database (run with local dev Postgres)"]
async fn sql_matches_inventory_engine_for_nullable_hosts() {
    let pool = common::build_test_db_pool().await.expect("database");
    let mut conn = pool.acquire().await.expect("connection");
    sqlx::query("CREATE TEMP TABLE host_cf_vis (id uuid, object_type text, site_id text, role_id text, tenant_id text, status text)")
        .execute(conn.as_mut()).await.unwrap();
    for row in rows() {
        sqlx::query("INSERT INTO host_cf_vis VALUES ($1,$2,$3,$4,$5,$6)")
            .bind(Uuid::parse_str(&row.id).unwrap())
            .bind(&row.object_type)
            .bind(&row.site_id)
            .bind(&row.role_id)
            .bind(&row.tenant_id)
            .bind(&row.status)
            .execute(conn.as_mut())
            .await
            .unwrap();
    }
    for (case, (policies, scopes)) in cases().into_iter().enumerate() {
        let predicate =
            compile_host_custom_field_visibility(&policies, &request(), scopes.as_deref()).unwrap();
        let mut query = QueryBuilder::<Postgres>::new("SELECT id, ");
        push_visibility_expr(&mut query, &predicate, &COLS);
        query.push(" AS allowed FROM host_cf_vis ORDER BY id");
        let results = query.build().fetch_all(conn.as_mut()).await.unwrap();
        for (actual, row) in results.iter().zip(rows()) {
            assert_eq!(actual.get::<Uuid, _>("id").to_string(), row.id);
            assert_eq!(
                actual.get::<bool, _>("allowed"),
                engine(&policies, &row, scopes.as_deref()),
                "case {case}, row {}",
                row.id
            );
        }
    }
}
