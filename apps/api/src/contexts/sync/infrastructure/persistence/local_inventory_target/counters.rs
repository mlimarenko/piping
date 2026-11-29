use std::collections::BTreeSet;

use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    ColumnValue, FieldKind, InventoryEntity, PlannedColumn, PlannedRow,
    effective_device_index_value,
};
use piping_inventory_domain::errors::AppError;

#[derive(Default)]
struct ClusterScope {
    location: Option<Uuid>,
    site: Option<Uuid>,
    region: Option<Uuid>,
    site_group: Option<Uuid>,
}

async fn final_uuid(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    entity: InventoryEntity,
    id: Uuid,
    column: &'static str,
) -> Result<Option<Uuid>, AppError> {
    let row = planned
        .iter()
        .find(|row| row.entity == entity && row.local_id == id);
    if let Some(value) = row.and_then(|row| {
        row.columns
            .iter()
            .find(|value| value.column == column && value.updatable)
    }) {
        return match value.value {
            ColumnValue::Uuid(value) => Ok(value),
            _ => Err(AppError::Conflict(
                "inventory_scope:invalid_reference".into(),
            )),
        };
    }
    let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT ");
    query
        .push(column)
        .push(" FROM ")
        .push(entity.table().expect("scope owner table"))
        .push(" WHERE id=")
        .push_bind(id);
    let value: Option<Option<Uuid>> = query.build_query_scalar().fetch_optional(&mut **tx).await?;
    Ok(value.flatten())
}

async fn project_cluster_scope(
    tx: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
    scope_type: Option<Uuid>,
    scope_id: Option<Uuid>,
) -> Result<ClusterScope, AppError> {
    let mut projected = ClusterScope::default();
    let (Some(scope_type), Some(scope_id)) = (scope_type, scope_id) else {
        return Ok(projected);
    };
    let kind: Option<(String, String)> =
        sqlx::query_as("SELECT app_label,model FROM inventory_content_type WHERE id=$1")
            .bind(scope_type)
            .fetch_optional(&mut **tx)
            .await?;
    match kind
        .as_ref()
        .map(|(app, model)| (app.as_str(), model.as_str()))
    {
        Some(("dcim", "location")) => {
            projected.location = Some(scope_id);
            projected.site =
                final_uuid(tx, planned, InventoryEntity::Location, scope_id, "site_id").await?;
        }
        Some(("dcim", "site")) => projected.site = Some(scope_id),
        Some(("dcim", "region")) => projected.region = Some(scope_id),
        Some(("dcim", "sitegroup")) => projected.site_group = Some(scope_id),
        _ => {
            return Err(AppError::Conflict(
                "inventory_scope:unsupported_cluster_scope".into(),
            ));
        }
    }
    if let Some(site) = projected.site {
        projected.region =
            final_uuid(tx, planned, InventoryEntity::Site, site, "region_id").await?;
        projected.site_group =
            final_uuid(tx, planned, InventoryEntity::Site, site, "group_id").await?;
    }
    Ok(projected)
}

/// Uniqueness assessment and the upsert consume the same final scope caches.
pub(super) async fn plan_cluster_scopes(
    tx: &mut Transaction<'_, Postgres>,
    planned: &mut [PlannedRow],
) -> Result<(), AppError> {
    let mut projections = Vec::new();
    for (index, row) in planned
        .iter()
        .enumerate()
        .filter(|(_, row)| row.entity == InventoryEntity::Cluster)
    {
        let current: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT to_jsonb(c) FROM virtualization_cluster c WHERE id=$1")
                .bind(row.local_id)
                .fetch_optional(&mut **tx)
                .await?;
        let uuid = |column| -> Result<Option<Uuid>, AppError> {
            match effective_device_index_value(row, current.as_ref(), column, true) {
                Some(serde_json::Value::Null) | None => Ok(None),
                Some(serde_json::Value::String(value)) => Uuid::parse_str(&value)
                    .map(Some)
                    .map_err(|_| AppError::Conflict("inventory_scope:invalid_reference".into())),
                _ => Err(AppError::Conflict(
                    "inventory_scope:invalid_reference".into(),
                )),
            }
        };
        projections.push((
            index,
            project_cluster_scope(tx, planned, uuid("scope_type_id")?, uuid("scope_id")?).await?,
        ));
    }
    for (index, scope) in projections {
        let row = &mut planned[index];
        for (column, value) in [
            ("_location_id", scope.location),
            ("_site_id", scope.site),
            ("_region_id", scope.region),
            ("_site_group_id", scope.site_group),
        ] {
            row.columns.retain(|existing| existing.column != column);
            row.columns.push(PlannedColumn {
                column,
                value: ColumnValue::Uuid(value),
                updatable: true,
            });
        }
    }
    Ok(())
}

pub(super) async fn cluster_scopes(
    transaction: &mut Transaction<'_, Postgres>,
    clusters: &[Uuid],
    locations: &[Uuid],
    sites: &[Uuid],
) -> Result<(), AppError> {
    if clusters.is_empty() && locations.is_empty() && sites.is_empty() {
        return Ok(());
    }
    let affected: Vec<(Uuid,Option<Uuid>,Option<Uuid>)>=sqlx::query_as(
        r#"SELECT owner.id,owner.scope_type_id,owner.scope_id FROM virtualization_cluster AS owner
           LEFT JOIN inventory_content_type AS scope ON scope.id = owner.scope_type_id
           LEFT JOIN dcim_location AS location ON scope.app_label = 'dcim' AND scope.model = 'location' AND location.id = owner.scope_id
           WHERE (
                owner.id = ANY($1)
               OR (scope.app_label = 'dcim' AND scope.model = 'location'
                   AND (owner.scope_id = ANY($2) OR location.site_id = ANY($3)))
               OR (scope.app_label = 'dcim' AND scope.model = 'site' AND owner.scope_id = ANY($3))
           )"#,
    )
    .bind(clusters)
    .bind(locations)
    .bind(sites)
    .fetch_all(&mut **transaction)
    .await?;
    for (id, scope_type, scope_id) in affected {
        let scope = project_cluster_scope(transaction, &[], scope_type, scope_id).await?;
        sqlx::query("UPDATE virtualization_cluster SET _location_id=$2,_site_id=$3,_region_id=$4,_site_group_id=$5 WHERE id=$1 AND ROW(_location_id,_site_id,_region_id,_site_group_id) IS DISTINCT FROM ROW($2::uuid,$3::uuid,$4::uuid,$5::uuid)")
            .bind(id).bind(scope.location).bind(scope.site).bind(scope.region).bind(scope.site_group)
            .execute(&mut **transaction).await?;
    }
    Ok(())
}

/// Resolve persisted owners before and after a component-only replay so an
/// omitted Device and both sides of a component move receive correct counts.
pub(super) async fn device_owners(
    transaction: &mut Transaction<'_, Postgres>,
    planned: &[PlannedRow],
) -> Result<Vec<Uuid>, AppError> {
    let mut devices: BTreeSet<_> = planned
        .iter()
        .filter(|row| row.entity == InventoryEntity::Device)
        .map(|row| row.local_id)
        .collect();
    for entity in InventoryEntity::all() {
        let Some(table) = entity.table() else {
            continue;
        };
        let owns_device = entity.field_iter().any(|field| {
            field.column() == "device_id"
                && matches!(
                    field.kind(),
                    FieldKind::ForeignKey {
                        target: Some(InventoryEntity::Device)
                    }
                )
        });
        if !owns_device {
            continue;
        }
        let ids: Vec<_> = planned
            .iter()
            .filter(|row| row.entity == entity)
            .map(|row| row.local_id)
            .collect();
        if ids.is_empty() {
            continue;
        }
        let mut query = sqlx::QueryBuilder::<Postgres>::new("SELECT DISTINCT device_id FROM ");
        query
            .push(table)
            .push(" WHERE id = ANY(")
            .push_bind(ids)
            .push(") AND device_id IS NOT NULL");
        let owners: Vec<Uuid> = query
            .build_query_scalar()
            .fetch_all(&mut **transaction)
            .await?;
        devices.extend(owners);
    }
    Ok(devices.into_iter().collect())
}

/// Rebuild inventory-derived columns from the committed graph, not remote caches.
pub(super) async fn recompute(
    transaction: &mut Transaction<'_, Postgres>,
    devices: &[Uuid],
    virtual_machines: &[Uuid],
    prefixes: &[Uuid],
) -> Result<(), AppError> {
    piping_inventory_domain::inventory::infrastructure::persistence::repositories::dcim::hardware_graph::recount_device_components(transaction, devices).await?;
    if !virtual_machines.is_empty() {
        sqlx::query!(
            r#"UPDATE virtualization_virtualmachine AS vm SET
                interface_count = (SELECT COUNT(*) FROM virtualization_vminterface WHERE virtual_machine_id = vm.id),
                virtual_disk_count = (SELECT COUNT(*) FROM virtualization_virtualdisk WHERE virtual_machine_id = vm.id)
               WHERE vm.id = ANY($1)"#,
            virtual_machines,
        ).execute(&mut **transaction).await?;
    }
    if !prefixes.is_empty() {
        sqlx::query!(
            r#"UPDATE ipam_prefix AS prefix SET
                _depth = (SELECT COUNT(*) FROM ipam_prefix AS ancestor
                    WHERE ancestor.vrf_id IS NOT DISTINCT FROM prefix.vrf_id
                      AND ancestor.prefix >> prefix.prefix)::smallint,
                _children = (SELECT COUNT(*) FROM ipam_prefix AS child
                    WHERE child.vrf_id IS NOT DISTINCT FROM prefix.vrf_id
                      AND prefix.prefix >> child.prefix
                      AND NOT EXISTS (SELECT 1 FROM ipam_prefix AS intermediate
                        WHERE intermediate.vrf_id IS NOT DISTINCT FROM prefix.vrf_id
                          AND prefix.prefix >> intermediate.prefix
                          AND intermediate.prefix >> child.prefix))
               WHERE prefix.id = ANY($1)"#,
            prefixes,
        )
        .execute(&mut **transaction)
        .await?;
        sqlx::query!(
            r#"UPDATE ipam_prefix AS prefix SET
                _site_id = CASE WHEN scope.app_label = 'dcim' AND scope.model = 'site' THEN prefix.scope_id END,
                _region_id = CASE WHEN scope.app_label = 'dcim' AND scope.model = 'region' THEN prefix.scope_id
                                  WHEN scope.app_label = 'dcim' AND scope.model = 'site' THEN site.region_id END,
                _site_group_id = CASE WHEN scope.app_label = 'dcim' AND scope.model = 'sitegroup' THEN prefix.scope_id
                                      WHEN scope.app_label = 'dcim' AND scope.model = 'site' THEN site.group_id END,
                _location_id = CASE WHEN scope.app_label = 'dcim' AND scope.model = 'location' THEN prefix.scope_id END
               FROM ipam_prefix AS owner
               LEFT JOIN inventory_content_type AS scope ON scope.id = owner.scope_type_id
               LEFT JOIN dcim_site AS site ON scope.app_label = 'dcim' AND scope.model = 'site' AND site.id = owner.scope_id
               WHERE owner.id = prefix.id AND prefix.id = ANY($1)"#,
            prefixes,
        ).execute(&mut **transaction).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires PostgreSQL; exercises the cluster scope projection"]
    async fn cluster_scope_projection_tracks_location_site_and_clear()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = sqlx::PgPool::connect(&std::env::var("PIPING_DATABASE__URL")?).await?;
        let mut tx = pool.begin().await?;
        for ddl in [
            "CREATE TEMP TABLE virtualization_cluster (id uuid PRIMARY KEY, scope_id uuid, scope_type_id uuid, _location_id uuid, _site_id uuid, _region_id uuid, _site_group_id uuid) ON COMMIT DROP",
            "CREATE TEMP TABLE inventory_content_type (id uuid PRIMARY KEY, app_label text, model text) ON COMMIT DROP",
            "CREATE TEMP TABLE dcim_location (id uuid PRIMARY KEY, site_id uuid) ON COMMIT DROP",
            "CREATE TEMP TABLE dcim_site (id uuid PRIMARY KEY, region_id uuid, group_id uuid) ON COMMIT DROP",
        ] {
            sqlx::query(ddl).execute(&mut *tx).await?;
        }
        let (cluster, site, location, region, group, site_type, location_type) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        sqlx::query("INSERT INTO inventory_content_type VALUES ($1, 'dcim', 'site'), ($2, 'dcim', 'location')")
            .bind(site_type).bind(location_type).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO dcim_site VALUES ($1, $2, $3)")
            .bind(site)
            .bind(region)
            .bind(group)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO dcim_location VALUES ($1, $2)")
            .bind(location)
            .bind(site)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO virtualization_cluster (id, scope_id, scope_type_id) VALUES ($1, $2, $3)",
        )
        .bind(cluster)
        .bind(location)
        .bind(location_type)
        .execute(&mut *tx)
        .await?;
        for (scope_id, scope_type, expected) in [
            (
                Some(location),
                Some(location_type),
                (Some(location), Some(site), Some(region), Some(group)),
            ),
            (
                Some(site),
                Some(site_type),
                (None, Some(site), Some(region), Some(group)),
            ),
            (None, None, (None, None, None, None)),
        ] {
            sqlx::query(
                "UPDATE virtualization_cluster SET scope_id=$2, scope_type_id=$3 WHERE id=$1",
            )
            .bind(cluster)
            .bind(scope_id)
            .bind(scope_type)
            .execute(&mut *tx)
            .await?;
            cluster_scopes(&mut tx, &[cluster], &[], &[]).await?;
            let actual: (Option<Uuid>, Option<Uuid>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
                "SELECT _location_id, _site_id, _region_id, _site_group_id FROM virtualization_cluster WHERE id=$1",
            ).bind(cluster).fetch_one(&mut *tx).await?;
            assert_eq!(actual, expected);
        }
        let (other_site, other_region, other_group, site_cluster) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        sqlx::query("INSERT INTO dcim_site VALUES ($1, $2, $3)")
            .bind(other_site)
            .bind(other_region)
            .bind(other_group)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE virtualization_cluster SET scope_id=$2, scope_type_id=$3 WHERE id=$1")
            .bind(cluster)
            .bind(location)
            .bind(location_type)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO virtualization_cluster (id, scope_id, scope_type_id) VALUES ($1, $2, $3)",
        )
        .bind(site_cluster)
        .bind(other_site)
        .bind(site_type)
        .execute(&mut *tx)
        .await?;
        cluster_scopes(&mut tx, &[cluster, site_cluster], &[], &[]).await?;
        sqlx::query("UPDATE dcim_location SET site_id=$2 WHERE id=$1")
            .bind(location)
            .bind(other_site)
            .execute(&mut *tx)
            .await?;
        cluster_scopes(&mut tx, &[], &[location], &[]).await?;
        let actual: (Option<Uuid>, Option<Uuid>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
            "SELECT _location_id, _site_id, _region_id, _site_group_id FROM virtualization_cluster WHERE id=$1",
        ).bind(cluster).fetch_one(&mut *tx).await?;
        assert_eq!(
            actual,
            (
                Some(location),
                Some(other_site),
                Some(other_region),
                Some(other_group)
            )
        );
        let (updated_region, updated_group) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("UPDATE dcim_site SET region_id=$2, group_id=$3 WHERE id=$1")
            .bind(other_site)
            .bind(updated_region)
            .bind(updated_group)
            .execute(&mut *tx)
            .await?;
        cluster_scopes(&mut tx, &[], &[], &[other_site]).await?;
        for id in [cluster, site_cluster] {
            let actual: (Option<Uuid>, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
                "SELECT _site_id, _region_id, _site_group_id FROM virtualization_cluster WHERE id=$1",
            ).bind(id).fetch_one(&mut *tx).await?;
            assert_eq!(
                actual,
                (Some(other_site), Some(updated_region), Some(updated_group))
            );
        }
        tx.rollback().await?;
        Ok(())
    }
}
