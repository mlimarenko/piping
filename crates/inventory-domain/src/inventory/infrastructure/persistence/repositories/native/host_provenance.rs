use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::errors::AppError;
use crate::inventory::domain::collected_presence::CollectedHostField;

/// Only scalar host fields whose persisted value can be compared without exposing facts.
pub(crate) async fn read(
    pool: &PgPool,
    id: Uuid,
    is_vm: bool,
) -> Result<Vec<CollectedHostField>, AppError> {
    let sql = if is_vm {
        "SELECT f.field_key, f.source_kind, f.source_id, f.observed_at, \
         f.observed_value IS NOT NULL AND NOT f.absent AND f.observed_value = CASE f.field_key \
           WHEN 'platform_id' THEN to_jsonb(h.platform_id) WHEN 'serial' THEN to_jsonb(h.serial) \
           WHEN 'resources.vcpus' THEN to_jsonb(h.vcpus) WHEN 'resources.memory' THEN to_jsonb(h.memory) \
           WHEN 'resources.disk' THEN to_jsonb(h.disk) END AS owned \
         FROM inventory_collected_field f JOIN virtualization_virtualmachine h ON h.id = f.inventory_id \
         WHERE f.inventory_kind = 'virtual_machine' AND f.inventory_id = $1 AND NOT f.absent AND f.observed_value IS NOT NULL AND f.observed_value <> 'null'::jsonb \
         AND f.field_key IN ('platform_id','serial','resources.vcpus','resources.memory','resources.disk') ORDER BY f.field_key"
    } else {
        "SELECT f.field_key, f.source_kind, f.source_id, f.observed_at, \
         f.observed_value IS NOT NULL AND NOT f.absent AND f.observed_value = CASE f.field_key \
           WHEN 'platform_id' THEN to_jsonb(h.platform_id) WHEN 'device_type_id' THEN to_jsonb(h.device_type_id) \
           WHEN 'serial' THEN to_jsonb(h.serial) END AS owned \
         FROM inventory_collected_field f JOIN dcim_device h ON h.id = f.inventory_id \
         WHERE f.inventory_kind = 'device' AND f.inventory_id = $1 AND NOT f.absent AND f.observed_value IS NOT NULL AND f.observed_value <> 'null'::jsonb \
         AND f.field_key IN ('platform_id','device_type_id','serial') ORDER BY f.field_key"
    };
    let rows = sqlx::query(sql).bind(id).fetch_all(pool).await?;
    rows.into_iter()
        .map(|row| {
            Ok(CollectedHostField {
                field: row.try_get("field_key")?,
                owned: row.try_get::<Option<bool>, _>("owned")?.unwrap_or(false),
                source_kind: row.try_get("source_kind")?,
                source_id: row.try_get("source_id")?,
                observed_at: row.try_get("observed_at")?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    #[tokio::test]
    #[ignore = "requires an isolated PostgreSQL test database"]
    async fn projects_current_and_manually_changed_fields_for_device_and_vm() {
        let url = std::env::var("PIPING_DATABASE__URL").expect("isolated PostgreSQL URL");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        for statement in [
            "CREATE TEMP TABLE dcim_device (id uuid PRIMARY KEY, platform_id uuid, device_type_id uuid, serial text)",
            "CREATE TEMP TABLE virtualization_virtualmachine (id uuid PRIMARY KEY, platform_id uuid, serial text, vcpus numeric, memory integer, disk integer)",
            "CREATE TEMP TABLE inventory_collected_field (inventory_kind text, inventory_id uuid, field_key text, source_kind text, source_id uuid, observed_at timestamptz, observed_value jsonb, absent boolean)",
        ] {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let device = Uuid::new_v4();
        let vm = Uuid::new_v4();
        let source = Uuid::new_v4();
        sqlx::query("INSERT INTO dcim_device (id, serial) VALUES ($1, 'manual')")
            .bind(device)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO virtualization_virtualmachine (id, vcpus) VALUES ($1, 2)")
            .bind(vm)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inventory_collected_field VALUES ('device', $1, 'serial', 'playbook_run', $3, '2026-01-01T00:00:00Z', '\"old\"'::jsonb, false), ('virtual_machine', $2, 'resources.vcpus', 'playbook_run', $3, '2026-01-01T00:00:00Z', '2'::jsonb, false)")
            .bind(device).bind(vm).bind(source).execute(&pool).await.unwrap();
        let device_fields = read(&pool, device, false).await.unwrap();
        assert_eq!(device_fields.len(), 1);
        assert!(!device_fields[0].owned);
        assert_eq!(device_fields[0].source_id, source);
        let vm_fields = read(&pool, vm, true).await.unwrap();
        assert_eq!(vm_fields.len(), 1);
        assert!(vm_fields[0].owned);
        assert!(read(&pool, Uuid::new_v4(), false).await.unwrap().is_empty());
    }
}
