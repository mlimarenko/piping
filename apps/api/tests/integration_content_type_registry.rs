//! Schema-drift + seed gate for the generic-FK content-type registry
//! (`contexts/inventory/domain/content_type::CONTENT_TYPES`).
//!
//! Codex-mandated condition 1: the registry is the ONLY source of truth, and
//! the DB must back every claim it makes. This test asserts, against a migrated
//! canonical database, that for EVERY registry def:
//!   - the target `table` exists and has `id` + a valid label expression,
//!   - the parent join (`parent.table`, `parent.fk`) exists when declared,
//!   - the closed-world `inventory_content_type_table()` projection of the
//!     def's `(app_label, model)` names that same table,
//!   - the ordered migrations seeded an `inventory_content_type` row for the
//!     def's `(app_label, model)` token.
//!
//! The label-source gate covers the whole registry, not a sample: a table added
//! to the registry without a `name` column fails here until its label expression
//! names the column that actually identifies the row. One fixture test then
//! resolves those identities through the production resolver, because a
//! syntactically valid projection is not proof that two rows stay apart.
//!
//! `#[ignore]`d like the other DB integration tests; run with the dev Postgres
//! (`make test`) or:
//!
//! ```text
//! cargo test --test integration_content_type_registry -- --ignored --test-threads=1
//! ```

mod common;

use piping_inventory_domain::inventory::domain::content_type::CONTENT_TYPES;
use piping_inventory_domain::inventory::infrastructure::persistence::SqlxObjectRefResolver;
use sqlx::Row;
use uuid::Uuid;

/// Acquire a migrated pool, or `None` if no test database is reachable (skip).
async fn migrated_pool() -> Result<sqlx::PgPool, Box<dyn std::error::Error + Send + Sync>> {
    let pool = common::build_test_db_pool().await?;
    piping_backend::storage::database::migrations::run_migrations(&pool)
        .await
        .map_err(|e| format!("run migrations: {e}"))?;
    Ok(pool)
}

/// True iff `table.column` exists in the `public` schema.
async fn column_exists(
    pool: &sqlx::PgPool,
    table: &str,
    column: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let row = sqlx::query(
        r#"
        SELECT EXISTS(
            SELECT 1 FROM information_schema.columns
            WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2
        ) AS present
        "#,
    )
    .bind(table)
    .bind(column)
    .fetch_one(pool)
    .await
    .map_err(|e| format!("information_schema.columns query: {e}"))?;
    Ok(row.try_get::<bool, _>("present").unwrap_or(false))
}

#[tokio::test]
#[ignore = "requires database (run via make test)"]
async fn every_registry_def_matches_schema() -> Result<(), Box<dyn std::error::Error + Send + Sync>>
{
    let pool = migrated_pool().await?;
    let mut invalid_labels = Vec::new();

    for def in CONTENT_TYPES {
        let token = def.token();
        assert!(
            column_exists(&pool, def.table, "id").await?,
            "{token}: table {} has no `id` column",
            def.table
        );
        // The registry and the seed-side mapping function must agree: tag scope,
        // custom-field ownership and the catalogue guards address tables through
        // this projection, so a registry entry the function maps elsewhere would
        // silently resolve a different physical table.
        let mapped: String = sqlx::query_scalar("SELECT inventory_content_type_table($1, $2)")
            .bind(def.app_label)
            .bind(def.model)
            .fetch_one(&pool)
            .await?;
        assert_eq!(
            mapped, def.table,
            "{token}: inventory_content_type_table projects {mapped}, the registry says {}",
            def.table
        );
        let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new("SELECT ");
        query
            .push(def.label_expression())
            .push(" FROM ")
            .push(def.table)
            .push(" t LIMIT 0");
        if let Err(error) = query.build().fetch_all(&pool).await {
            invalid_labels.push(format!(
                "{token}: invalid label expression for {}: {error}",
                def.table
            ));
        }
        if let Some(parent) = def.parent {
            assert!(
                column_exists(&pool, def.table, parent.fk).await?,
                "{token}: table {} has no parent fk column `{}`",
                def.table,
                parent.fk
            );
            assert!(
                column_exists(&pool, parent.table, "id").await?,
                "{token}: parent table {} has no `id` column",
                parent.table
            );
            assert!(
                column_exists(&pool, parent.table, "name").await?,
                "{token}: parent table {} has no `name` column",
                parent.table
            );
        }
    }
    assert!(invalid_labels.is_empty(), "{}", invalid_labels.join("\n"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires database (run via make test)"]
async fn every_registry_token_is_seeded() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = migrated_pool().await?;

    for def in CONTENT_TYPES {
        let token = def.token();
        let row = sqlx::query(
            "SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2",
        )
        .bind(def.app_label)
        .bind(def.model)
        .fetch_optional(&pool)
        .await
        .expect("inventory_content_type lookup");
        assert!(
            row.is_some(),
            "{token}: no seeded inventory_content_type row (seed migration missing it)"
        );
    }
    Ok(())
}

/// Seeded `inventory_content_type` id for a canonical token.
async fn content_type_id(
    pool: &sqlx::PgPool,
    app_label: &str,
    model: &str,
) -> Result<Uuid, Box<dyn std::error::Error + Send + Sync>> {
    Ok(
        sqlx::query("SELECT id FROM inventory_content_type WHERE app_label = $1 AND model = $2")
            .bind(app_label)
            .bind(model)
            .fetch_one(pool)
            .await
            .map_err(|error| format!("content type {app_label}.{model}: {error}"))?
            .try_get("id")?,
    )
}

/// Registered types whose identity is not a `name` column must resolve a label
/// that keeps their rows apart, and a declared parent must still qualify it.
///
/// Fixtures are the cheapest rows that exercise each identity source: an empty
/// cable label, a MAC address, a numeric ASN, an address range and a
/// site-scoped power panel. Labels are compared with the fixture values and with
/// each other — never with a copied registry constant.
#[tokio::test]
#[ignore = "requires database (run via make test)"]
async fn non_name_labels_identify_rows_and_keep_parent_qualification()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = migrated_pool().await?;
    let resolver = SqlxObjectRefResolver::new(pool.clone());
    let suffix = common::unique_suffix();

    let site_id = Uuid::now_v7();
    let site_name = format!("registry-site-{suffix}");
    sqlx::query(
        r#"
        INSERT INTO dcim_site (
            id, custom_field_data, name, slug, status, facility, description,
            physical_address, shipping_address, comments
        )
        VALUES ($1, '{}'::jsonb, $2, $2, 'active', '', '', '', '', '')
        "#,
    )
    .bind(site_id)
    .bind(&site_name)
    .execute(&pool)
    .await?;

    let mut panel_ids = Vec::new();
    let mut panel_names = Vec::new();
    for index in 0..2 {
        let id = Uuid::now_v7();
        let name = format!("registry-panel-{suffix}-{index}");
        sqlx::query(
            "INSERT INTO dcim_powerpanel (id, custom_field_data, name, site_id, comments, description) \
             VALUES ($1, '{}'::jsonb, $2, $3, '', '')",
        )
        .bind(id)
        .bind(&name)
        .bind(site_id)
        .execute(&pool)
        .await?;
        panel_ids.push(id);
        panel_names.push(name);
    }

    // An empty cable label must fall back to the row identity, not to "".
    let mut cable_ids = Vec::new();
    for _ in 0..2 {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO dcim_cable \
             (id, custom_field_data, status, label, color, description, profile, comments) \
             VALUES ($1, '{}'::jsonb, 'connected', '', 'aaaaaa', '', '', '')",
        )
        .bind(id)
        .execute(&pool)
        .await?;
        cable_ids.push(id);
    }

    let mut mac_ids = Vec::new();
    let mut mac_labels = Vec::new();
    for index in 0..2 {
        let id = Uuid::now_v7();
        let bytes = id.as_bytes();
        let mac = format!("02:00:00:{index:02x}:{:02x}:{:02x}", bytes[0], bytes[1]);
        sqlx::query(
            "INSERT INTO dcim_macaddress (id, custom_field_data, description, comments, mac_address) \
             VALUES ($1, '{}'::jsonb, '', '', $2::macaddr)",
        )
        .bind(id)
        .bind(&mac)
        .execute(&pool)
        .await?;
        mac_ids.push(id);
        mac_labels.push(mac);
    }

    let rir_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO ipam_rir (id, custom_field_data, name, slug, is_private, description, comments) \
         VALUES ($1, '{}'::jsonb, $2, $2, false, '', '')",
    )
    .bind(rir_id)
    .bind(format!("registry-rir-{suffix}"))
    .execute(&pool)
    .await?;

    let mut asn_ids = Vec::new();
    for _ in 0..2 {
        let id = Uuid::now_v7();
        let asn = 3_000_000_000_i64 + (id.as_u128() % 1_000_000_000) as i64;
        sqlx::query(
            "INSERT INTO ipam_asn (id, custom_field_data, asn, description, rir_id, comments) \
             VALUES ($1, '{}'::jsonb, $2, '', $3, '')",
        )
        .bind(id)
        .bind(asn)
        .bind(rir_id)
        .execute(&pool)
        .await?;
        asn_ids.push(id);
    }

    let mut range_ids = Vec::new();
    let ranges = [
        ("198.51.100.0", "198.51.100.1"),
        ("198.51.100.4", "198.51.100.7"),
    ];
    for (start, end) in ranges {
        let id = Uuid::now_v7();
        sqlx::query(
            r#"
            INSERT INTO ipam_iprange (
                id, custom_field_data, start_address, end_address, size, status,
                description, comments, mark_utilized, mark_populated
            )
            VALUES ($1, '{}'::jsonb, $2::inet, $3::inet, 2, 'active', '', '', false, false)
            "#,
        )
        .bind(id)
        .bind(start)
        .bind(end)
        .execute(&pool)
        .await?;
        range_ids.push(id);
    }

    let cable_type = content_type_id(&pool, "dcim", "cable").await?;
    let mac_type = content_type_id(&pool, "dcim", "macaddress").await?;
    let asn_type = content_type_id(&pool, "ipam", "asn").await?;
    let range_type = content_type_id(&pool, "ipam", "iprange").await?;
    let panel_type = content_type_id(&pool, "dcim", "powerpanel").await?;

    let pairs: Vec<(Uuid, Uuid)> = cable_ids
        .iter()
        .map(|id| (cable_type, *id))
        .chain(mac_ids.iter().map(|id| (mac_type, *id)))
        .chain(asn_ids.iter().map(|id| (asn_type, *id)))
        .chain(range_ids.iter().map(|id| (range_type, *id)))
        .chain(panel_ids.iter().map(|id| (panel_type, *id)))
        .collect();
    let labels = resolver.resolve(&pairs).await.expect("resolve labels");
    let label = |content_type: Uuid, id: Uuid| {
        labels
            .get(&(content_type, id))
            .and_then(|reference| reference.label.clone())
            .unwrap_or_else(|| panic!("no label resolved for {content_type}/{id}"))
    };

    for id in &cable_ids {
        assert_eq!(
            label(cable_type, *id),
            id.to_string(),
            "an empty cable label must resolve the row identity"
        );
    }
    for (id, mac) in mac_ids.iter().zip(&mac_labels) {
        assert_eq!(label(mac_type, *id), *mac, "a MAC label is its address");
    }
    let asn_labels: Vec<String> = asn_ids.iter().map(|id| label(asn_type, *id)).collect();
    assert_ne!(
        asn_labels[0], asn_labels[1],
        "two ASNs must not resolve the same label"
    );
    let range_labels: Vec<String> = range_ids.iter().map(|id| label(range_type, *id)).collect();
    for (resolved, (start, end)) in range_labels.iter().zip(ranges) {
        assert!(
            resolved.contains(start) && resolved.contains(end),
            "an IP range label must name both endpoints: {resolved}"
        );
    }
    assert_ne!(
        range_labels[0], range_labels[1],
        "two IP ranges must not resolve the same label"
    );
    for (id, name) in panel_ids.iter().zip(&panel_names) {
        assert_eq!(
            label(panel_type, *id),
            format!("{name} @ {site_name}"),
            "a power panel label is qualified by its site"
        );
    }
    use piping_inventory_domain::access_control::domain::VisibilityPredicate;
    let mut visibility = std::collections::HashMap::from([
        ("dcim.powerpanel".to_owned(), VisibilityPredicate::Always),
        ("dcim.site".to_owned(), VisibilityPredicate::Never),
    ]);
    let visible_labels = resolver.resolve_visible(&pairs, &visibility).await?;
    for (id, name) in panel_ids.iter().zip(&panel_names) {
        assert_eq!(
            visible_labels[&(panel_type, *id)].label.as_deref(),
            Some(name.as_str()),
            "a visible child's label must not disclose its hidden parent's name"
        );
    }
    for id in &cable_ids {
        assert!(
            visible_labels[&(cable_type, *id)].label.is_none(),
            "a missing type grant must withhold its label"
        );
    }
    visibility.insert("dcim.site".to_owned(), VisibilityPredicate::Always);
    let qualified = resolver.resolve_visible(&pairs, &visibility).await?;
    for id in &panel_ids {
        assert_eq!(
            qualified[&(panel_type, *id)].label,
            labels[&(panel_type, *id)].label
        );
    }
    visibility.insert("dcim.powerpanel".to_owned(), VisibilityPredicate::Never);
    let denied = resolver.resolve_visible(&pairs, &visibility).await?;
    for id in &panel_ids {
        let reference = &denied[&(panel_type, *id)];
        assert_eq!(reference.object_id, *id);
        assert!(reference.label.is_none());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires database (run via make test)"]
async fn native_tag_reference_does_not_make_tags_taggable()
-> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let pool = migrated_pool().await?;
    let row = sqlx::query(
        "SELECT inventory_content_type_table('extras', 'tag') AS table_name, \
         EXISTS (SELECT 1 FROM inventory_tag_subjects() WHERE table_name = 'inventory_tag') AS taggable",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(row.try_get::<String, _>("table_name")?, "inventory_tag");
    assert!(!row.try_get::<bool, _>("taggable")?);

    let mut tx = pool.begin().await?;
    let tag_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO inventory_tag (name, slug) VALUES ('Registry scope refusal', $1) RETURNING id",
    )
    .bind(format!("registry-scope-{}", uuid::Uuid::now_v7()))
    .fetch_one(&mut *tx)
    .await?;
    let error = sqlx::query(
        "INSERT INTO inventory_tag_object_type (tag_id, content_type_id) \
         SELECT $1, id FROM inventory_content_type WHERE app_label = 'extras' AND model = 'tag'",
    )
    .bind(tag_id)
    .execute(&mut *tx)
    .await
    .expect_err("a content-type reference must not allow tags on tags");
    assert_eq!(
        error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23514")
    );
    tx.rollback().await?;
    Ok(())
}
