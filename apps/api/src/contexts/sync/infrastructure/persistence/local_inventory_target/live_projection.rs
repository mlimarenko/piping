use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::contexts::sync::domain::inventory_sync::{
    InventoryBinding, InventoryIdentity, InventoryValue, LiveProjection, MappingConfigDocument,
    RemoteLiveProjection, SourceRecord, SyncScope, normalize_netbox_id,
};
use crate::contexts::sync::domain::inventory_target_schema::{
    FieldKind, InventoryEntity, InventoryField,
};
use crate::contexts::sync::domain::live_decision::field_fingerprint;
use crate::contexts::sync::domain::{FieldMapping, TransformDirection, evaluate_expression};
use crate::contexts::sync::infrastructure::persistence::live_state::{
    LiveIdentity, LiveKey, mapping_fingerprint,
};
use crate::integrations::netbox::registry::NetboxResourceDescriptor;
use piping_inventory_domain::errors::AppError;

use super::{PreparedColumns, SourceTimestamps, bind_mapping};

fn invalid(code: &str) -> AppError {
    AppError::Validation(format!("live_projection:{code}"))
}

fn observed_scalar(value: &InventoryValue) -> Result<Value, AppError> {
    Ok(match value {
        InventoryValue::Null => Value::Null,
        InventoryValue::Boolean { value } => Value::Bool(*value),
        InventoryValue::Integer { value } => Value::from(*value),
        InventoryValue::Number { value } => Value::Number(
            serde_json::Number::from_f64(*value).ok_or_else(|| invalid("non_finite_number"))?,
        ),
        InventoryValue::Text { value } => Value::String(value.clone()),
        InventoryValue::Json { value } => value.clone(),
    })
}

fn observed_id(external_id: &str) -> Result<Value, AppError> {
    normalize_netbox_id(&Value::String(external_id.to_owned()))?
        .parse::<u64>()
        .map(Value::from)
        .map_err(|_| invalid("invalid_relation_id"))
}

pub(super) fn project_remote(
    config: &MappingConfigDocument,
    record: &SourceRecord,
    expected: &InventoryIdentity,
) -> Result<RemoteLiveProjection, AppError> {
    let entity = expected.entity;
    let expected_id = normalize_netbox_id(&Value::String(expected.external_id.clone()))?;
    if expected.domain_id.is_nil()
        || config.source_domain_id != expected.domain_id
        || record.identity.source_domain_id != expected.domain_id
        || record.identity.entity.as_str() != entity.source_key()
        || normalize_netbox_id(&Value::String(record.identity.external_id.clone()))? != expected_id
    {
        return Err(invalid("remote_identity_mismatch"));
    }
    config
        .target_sync_request()
        .ensure_supported_for(SyncScope::LiveRecord)?;
    let mappings: Vec<_> = config
        .entity_mappings
        .iter()
        .filter(|mapping| {
            mapping.enabled
                && mapping.source_entity == entity.source_key()
                && mapping.target_entity == entity.target_key()
        })
        .collect();
    let [mapping] = mappings.as_slice() else {
        return Err(invalid("mapping"));
    };
    let mut row = PreparedColumns::default();
    let mut field_fingerprints = BTreeMap::new();
    let sample = Value::Object(record.fields.clone());
    let mut seen = HashSet::new();
    // Observe only authored fields, using the same checked binder as writes.
    // Whole-snapshot analysis requires unmapped fields and external graph
    // evidence; neither is needed to observe a mapped value without writing it.
    for field in config
        .field_mappings
        .iter()
        .filter(|field| field.entity_mapping_id == mapping.id)
    {
        if !seen.insert(&field.target_field) {
            return Err(invalid("duplicate_field"));
        }
        if entity.field(&field.target_field).is_none() && field.target_field != "custom_fields" {
            return Err(invalid("unsupported_field"));
        }
        if field_fingerprints
            .insert(
                field.source_field.clone(),
                field_fingerprint(entity, field)?,
            )
            .is_some()
        {
            return Err(invalid("duplicate_source_field"));
        }
        if !expression_paths_present(&field.forward_transform_json, &sample) {
            continue;
        }
        bind_mapping(entity, record, field, &sample, &mut row).map_err(|(code, _)| {
            AppError::Validation(format!(
                "live_projection:remote_field_invalid:{}:{code:?}",
                field.target_field
            ))
        })?;
    }
    let timestamps =
        SourceTimestamps::from_record(record).map_err(|_| invalid("remote_timestamp_invalid"))?;
    let mut values = BTreeMap::new();
    for (field, value) in &row.scalars {
        values.insert(field.name().to_owned(), observed_scalar(value)?);
    }
    for (field, reference) in &row.references {
        let mut value = observed_id(&reference.external_id)?;
        if let FieldKind::GenericReference {
            source_type_field, ..
        } = field.kind()
        {
            let object_type = reference
                .type_token
                .as_ref()
                .ok_or_else(|| invalid("unknown_content_type"))?;
            values.insert(
                source_type_field.to_owned(),
                Value::String(object_type.clone()),
            );
            value = serde_json::json!({"object_type":object_type,"id":value});
        }
        values.insert(field.name().to_owned(), value);
    }
    for field in &row.cleared {
        values.insert(field.name().to_owned(), Value::Null);
        if let FieldKind::GenericReference {
            source_type_field, ..
        } = field.kind()
        {
            values.insert(source_type_field.to_owned(), Value::Null);
        }
    }
    for (field, references) in &row.junctions {
        let mut members = references
            .iter()
            .map(|reference| {
                if matches!(field.kind(), FieldKind::ContentTypeJunction { .. }) {
                    reference
                        .type_token
                        .as_ref()
                        .map(|value| Value::String(value.clone()))
                        .ok_or_else(|| invalid("unknown_content_type"))
                } else {
                    observed_id(&reference.external_id)
                }
            })
            .collect::<Result<Vec<_>, AppError>>()?;
        members.sort_by_key(Value::to_string);
        values.insert(field.name().to_owned(), Value::Array(members));
    }
    if let Some(tags) = &row.tags {
        let mut members = tags
            .iter()
            .map(|tag| observed_id(&tag.external_id))
            .collect::<Result<Vec<_>, _>>()?;
        members.sort_by_key(Value::to_string);
        values.insert("tags".into(), Value::Array(members));
    }
    if let Some(custom_fields) = &row.custom_fields
        && let Some(field) = entity
            .field_iter()
            .find(|field| field.column() == "custom_field_data")
    {
        values.insert(field.name().into(), Value::Object(custom_fields.clone()));
    }
    Ok(RemoteLiveProjection {
        identity: expected.clone(),
        field_fingerprints,
        values,
        modified_at: timestamps.updated.flatten(),
    })
}

fn expression_paths_present(expression: &Value, sample: &Value) -> bool {
    match expression {
        Value::Object(object) => object.iter().all(|(key, value)| {
            if key == "field" {
                value.as_str().is_some_and(|path| {
                    path.split('.')
                        .try_fold(sample, |cursor, part| cursor.get(part))
                        .is_some()
                })
            } else {
                expression_paths_present(value, sample)
            }
        }),
        Value::Array(items) => items
            .iter()
            .all(|item| expression_paths_present(item, sample)),
        _ => true,
    }
}

async fn binding_id(
    tx: &mut Transaction<'_, Postgres>,
    provider: Uuid,
    entity: InventoryEntity,
    id: Uuid,
) -> Result<Value, AppError> {
    let external = sqlx::query_scalar::<_, String>("SELECT external_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND target_entity=$3 AND local_id=$4")
        .bind(provider).bind(entity.source_key()).bind(entity.target_key()).bind(id)
        .fetch_optional(&mut **tx).await?.ok_or_else(|| invalid("unbound_relation"))?;
    let canonical = normalize_netbox_id(&Value::String(external))?;
    let number = canonical
        .parse::<u64>()
        .map_err(|_| invalid("invalid_relation_id"))?;
    Ok(Value::from(number))
}

async fn column(
    tx: &mut Transaction<'_, Postgres>,
    entity: InventoryEntity,
    column: &'static str,
    id: Uuid,
) -> Result<Value, AppError> {
    let table = entity.table().ok_or_else(|| invalid("not_a_row"))?;
    // Identifiers are taken exclusively from the closed inventory catalogue.
    let statement = format!("SELECT to_jsonb(t.{column}) AS value FROM {table} t WHERE t.id=$1");
    let row = sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(|| invalid("local_row_missing"))?;
    Ok(row
        .try_get::<Option<Value>, _>("value")?
        .unwrap_or(Value::Null))
}

fn uuid_value(value: &Value) -> Result<Uuid, AppError> {
    value
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| invalid("invalid_local_reference"))
}

async fn field_value(
    tx: &mut Transaction<'_, Postgres>,
    provider: Uuid,
    entity: InventoryEntity,
    id: Uuid,
    field: InventoryField,
) -> Result<Value, AppError> {
    match field.kind() {
        FieldKind::Scalar => column(tx, entity, field.column(), id).await,
        FieldKind::ForeignKey { target } => {
            let value = column(tx, entity, field.column(), id).await?;
            if value.is_null() {
                return Ok(value);
            }
            binding_id(
                tx,
                provider,
                target.ok_or_else(|| invalid("unsupported_relation"))?,
                uuid_value(&value)?,
            )
            .await
        }
        FieldKind::GenericReference {
            type_column,
            allowed,
            ..
        } => {
            let value = column(tx, entity, field.column(), id).await?;
            if value.is_null() {
                return Ok(value);
            }
            let type_id = uuid_value(&column(tx, entity, type_column, id).await?)?;
            let row =
                sqlx::query("SELECT app_label, model FROM inventory_content_type WHERE id=$1")
                    .bind(type_id)
                    .fetch_optional(&mut **tx)
                    .await?
                    .ok_or_else(|| invalid("unknown_content_type"))?;
            let app: String = row.try_get("app_label")?;
            let model: String = row.try_get("model")?;
            let target = InventoryEntity::from_content_type(&app, &model)
                .filter(|e| allowed.contains(e))
                .ok_or_else(|| invalid("unsupported_relation"))?;
            binding_id(tx, provider, target, uuid_value(&value)?).await
        }
        FieldKind::Tags => {
            let value = column(tx, entity, field.column(), id).await?;
            let values = value.as_array().ok_or_else(|| invalid("invalid_tags"))?;
            let mut result = Vec::new();
            for value in values {
                result.push(
                    binding_id(tx, provider, InventoryEntity::Tag, uuid_value(value)?).await?,
                );
            }
            result.sort_by_key(Value::to_string);
            Ok(Value::Array(result))
        }
        FieldKind::Junction {
            table,
            local_column,
            remote_column,
            target,
        } => {
            let target = target.ok_or_else(|| invalid("unsupported_relation"))?;
            let statement = format!(
                "SELECT {remote_column} AS id FROM {table} WHERE {local_column}=$1 ORDER BY {remote_column}"
            );
            // All identifiers originate in FieldKind's closed static catalogue.
            let rows = sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                .bind(id)
                .fetch_all(&mut **tx)
                .await?;
            let mut result = Vec::new();
            for row in rows {
                result.push(binding_id(tx, provider, target, row.try_get("id")?).await?);
            }
            result.sort_by_key(Value::to_string);
            Ok(Value::Array(result))
        }
        FieldKind::ContentTypeJunction {
            table,
            local_column,
            remote_column,
        } => {
            let statement = format!(
                "SELECT c.app_label, c.model FROM {table} j JOIN inventory_content_type c ON c.id=j.{remote_column} WHERE j.{local_column}=$1 ORDER BY c.app_label,c.model"
            );
            // All identifiers originate in FieldKind's closed static catalogue.
            let rows = sqlx::query(sqlx::AssertSqlSafe(statement.as_str()))
                .bind(id)
                .fetch_all(&mut **tx)
                .await?;
            let values = rows
                .into_iter()
                .map(|row| -> Result<Value, sqlx::Error> {
                    Ok(Value::String(format!(
                        "{}.{}",
                        row.try_get::<String, _>("app_label")?,
                        row.try_get::<String, _>("model")?
                    )))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Value::Array(values))
        }
        FieldKind::SelectorRows { .. } => Err(invalid("unsupported_field_kind")),
    }
}

struct ComparisonProjection<'a> {
    projection: LiveProjection,
    sample: Value,
    generic_types: BTreeMap<String, (&'static str, Value)>,
    fields: Vec<&'a FieldMapping>,
}

/// Local values in the decision representation, without observing reverse
/// remote values. Callers must not use this projection to write the remote
/// side; a decision that needs those values must use the full projection.
pub(super) async fn project_comparison_in_transaction(
    mut tx: &mut Transaction<'_, Postgres>,
    config: &MappingConfigDocument,
    entity: InventoryEntity,
    local_id: Uuid,
) -> Result<LiveProjection, AppError> {
    Ok(
        comparison_in_transaction(&mut *tx, config, entity, local_id)
            .await?
            .projection,
    )
}

async fn comparison_in_transaction<'a>(
    mut tx: &mut Transaction<'_, Postgres>,
    config: &'a MappingConfigDocument,
    entity: InventoryEntity,
    local_id: Uuid,
) -> Result<ComparisonProjection<'a>, AppError> {
    if local_id.is_nil() || config.source_domain_id.is_nil() {
        return Err(invalid("identity"));
    }
    let mappings: Vec<_> = config
        .entity_mappings
        .iter()
        .filter(|m| {
            m.enabled
                && m.source_entity == entity.source_key()
                && m.target_entity == entity.target_key()
        })
        .collect();
    let [mapping] = mappings.as_slice() else {
        return Err(invalid("mapping"));
    };
    let table = entity.table().ok_or_else(|| invalid("not_a_row"))?;
    let statement = format!("SELECT EXISTS (SELECT 1 FROM {table} WHERE id=$1)");
    // Table name is selected from InventoryEntity's closed catalogue.
    if !sqlx::query_scalar::<_, bool>(sqlx::AssertSqlSafe(statement.as_str()))
        .bind(local_id)
        .fetch_one(&mut **tx)
        .await?
    {
        return Err(invalid("local_row_missing"));
    }
    let external_id = sqlx::query_scalar::<_, String>("SELECT external_id FROM sync_inventory_binding WHERE domain_id=$1 AND source_entity=$2 AND target_entity=$3 AND local_id=$4")
        .bind(config.source_domain_id).bind(entity.source_key()).bind(entity.target_key()).bind(local_id)
        .fetch_optional(&mut **tx).await?;
    if let Some(id) = &external_id {
        normalize_netbox_id(&Value::String(id.clone()))?;
    }
    let state = sqlx::query("SELECT local_generation, sync_revision, target_entity, external_id FROM sync_live_state WHERE domain_id=$1 AND source_entity=$2 AND local_id=$3")
        .bind(config.source_domain_id).bind(entity.source_key()).bind(local_id).fetch_optional(&mut **tx).await?;
    if let Some(state) = &state {
        if state.try_get::<String, _>("target_entity")? != entity.target_key()
            || state.try_get::<Option<String>, _>("external_id")? != external_id
        {
            return Err(invalid("binding_mismatch"));
        }
    }
    let mut local = BTreeMap::new();
    let mut fingerprints = BTreeMap::new();
    let mut names = HashSet::new();
    let mut generic_types = BTreeMap::new();
    let fields: Vec<_> = config
        .field_mappings
        .iter()
        .filter(|f| f.entity_mapping_id == mapping.id)
        .collect();
    for mapping in &fields {
        if !names.insert(&mapping.source_field) {
            return Err(invalid("duplicate_source_field"));
        }
        let field = entity
            .field(&mapping.target_field)
            .ok_or_else(|| invalid("unsupported_field"))?;
        let value = field_value(&mut tx, config.source_domain_id, entity, local_id, field).await?;
        if let FieldKind::GenericReference {
            type_column,
            source_type_field,
            ..
        } = field.kind()
        {
            let type_value = column(&mut tx, entity, type_column, local_id).await?;
            if value.is_null() != type_value.is_null() {
                return Err(invalid("incomplete_generic_reference"));
            }
            let token = if type_value.is_null() {
                Value::Null
            } else {
                let row =
                    sqlx::query("SELECT app_label,model FROM inventory_content_type WHERE id=$1")
                        .bind(uuid_value(&type_value)?)
                        .fetch_optional(&mut **tx)
                        .await?
                        .ok_or_else(|| invalid("unknown_content_type"))?;
                Value::String(format!(
                    "{}.{}",
                    row.try_get::<String, _>("app_label")?,
                    row.try_get::<String, _>("model")?
                ))
            };
            local.insert(source_type_field.to_string(), token.clone());
            generic_types.insert(mapping.source_field.clone(), (source_type_field, token));
        }
        local.insert(mapping.target_field.clone(), value);
        fingerprints.insert(
            mapping.source_field.clone(),
            field_fingerprint(entity, mapping)?,
        );
    }
    let mut comparison_values = local.clone();
    for mapping in &fields {
        let field = entity
            .field(&mapping.target_field)
            .ok_or_else(|| invalid("unsupported_field"))?;
        if let FieldKind::GenericReference {
            source_type_field, ..
        } = field.kind()
        {
            let value = &local[&mapping.target_field];
            comparison_values.insert(
                mapping.target_field.clone(),
                if value.is_null() {
                    Value::Null
                } else {
                    serde_json::json!({"object_type":local[source_type_field],"id":value})
                },
            );
        }
    }
    let sample = Value::Object(
        local
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Map<_, _>>(),
    );
    let identity = LiveIdentity {
        domain_id: config.source_domain_id,
        entity,
        external_id,
    };
    let fingerprint = mapping_fingerprint(
        &LiveKey {
            identity: identity.clone(),
            local_id,
        },
        config,
    )?;
    Ok(ComparisonProjection {
        projection: LiveProjection {
            local_id,
            comparison_values,
            binding: identity
                .external_id
                .as_ref()
                .map(|external_id| InventoryBinding {
                    identity: InventoryIdentity {
                        domain_id: identity.domain_id,
                        entity,
                        external_id: external_id.clone(),
                    },
                    local_id,
                }),
            local_values: local,
            remote_values: BTreeMap::new(),
            field_fingerprints: fingerprints,
            mapping_fingerprint: fingerprint,
            local_generation: state
                .as_ref()
                .map(|r| r.try_get("local_generation"))
                .transpose()?,
            sync_revision: state
                .as_ref()
                .map(|r| r.try_get("sync_revision"))
                .transpose()?,
        },
        sample,
        generic_types,
        fields,
    })
}

pub(crate) async fn project_in_transaction(
    mut tx: &mut Transaction<'_, Postgres>,
    config: &MappingConfigDocument,
    entity: InventoryEntity,
    local_id: Uuid,
    remote: &NetboxResourceDescriptor,
) -> Result<LiveProjection, AppError> {
    let ComparisonProjection {
        mut projection,
        sample,
        generic_types,
        fields,
    } = comparison_in_transaction(&mut *tx, config, entity, local_id).await?;
    if remote.resource_key != entity.source_key() {
        return Err(invalid("identity"));
    }
    let local = &projection.local_values;
    let mut writable = BTreeMap::new();
    for mapping in fields {
        let Some(expr) = &mapping.reverse_transform_json else {
            continue;
        };
        if !local.contains_key(&mapping.target_field) || !expression_paths_present(expr, &sample) {
            continue;
        }
        let meta = remote
            .fields_meta
            .iter()
            .find(|f| f.name == mapping.source_field)
            .ok_or_else(|| invalid("unknown_remote_field"))?;
        if meta.read_only {
            return Err(invalid("remote_read_only"));
        }
        let value = evaluate_expression(expr, &sample, TransformDirection::Reverse)?;
        if value.is_null() && meta.required {
            return Err(invalid("remote_not_nullable"));
        }
        if writable
            .insert(mapping.source_field.clone(), value)
            .is_some()
        {
            return Err(invalid("duplicate_remote_field"));
        }
        if let Some((name, value)) = generic_types.get(&mapping.source_field) {
            let meta = remote
                .fields_meta
                .iter()
                .find(|field| field.name == *name)
                .ok_or_else(|| invalid("unknown_remote_type_field"))?;
            if meta.read_only
                || (value.is_null() && meta.required)
                || writable
                    .insert((*name).to_string(), value.clone())
                    .is_some()
            {
                return Err(invalid("remote_type_field"));
            }
        }
    }
    projection.remote_values = writable;
    Ok(projection)
}
