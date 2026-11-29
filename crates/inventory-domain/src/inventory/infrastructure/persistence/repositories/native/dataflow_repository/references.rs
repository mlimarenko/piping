//! Authority for the IP ranges a selector set attaches.
//!
//! A flow side and an address-group member are the same selector row, so both
//! writers (`dataflow_repository` and `catalog_repository`) reach an IP range
//! through the same storage. Writing such a selector attaches a read dependency
//! the caller did not have: the parent collection action and the reference's
//! existence say nothing about whether the caller may read that range. This
//! module owns that one decision for both writers: the dependency set, the lock
//! order, the persisted projection and the replay before commit.
//!
//! A range is reached directly (`object_type = ipam.iprange`) or through a
//! persisted address group, whose `member` rows are read under the group's row
//! lock. Membership cannot nest (the member validator rejects another address
//! group), so one level is the complete dependency set.

use super::*;
use crate::{access_control::domain::Action, inventory::application::InventoryMutationAuthorizer};
use serde_json::Value;
use sqlx::{Row, postgres::PgRow};

/// One recorded `Read` decision, replayed on the writer's own transaction.
pub type DecidedRange = (Uuid, Value);

/// Decide every IP range the candidate selector set adds over the locked
/// preimage, and record the decisions for replay.
///
/// The preimage selector set is the persisted one read under the writer's own
/// row lock; a create passes an empty preimage, so every effective range is new.
/// A range present in both sets is retained, needs no new read right, and its
/// mutation echo already renders no label. A range only in the preimage is a
/// detach, which needs no read right either.
///
/// The address groups of both sets are locked `FOR SHARE` in sorted order before
/// their members are read, so a concurrent member rewrite - which locks the same
/// group row `FOR UPDATE` first - cannot change the dependency set between the
/// decision and the write. The newly attached range rows are then locked
/// `FOR SHARE` in sorted order, and their projection is built from the persisted
/// row and the registry's declared keys, never from the request payload.
pub async fn attach_new_ranges(
    connection: &mut PgConnection,
    authorize: &mut dyn InventoryMutationAuthorizer,
    original: &[&DataflowEndpointInput],
    candidate: &[&DataflowEndpointInput],
) -> Result<Vec<DecidedRange>, AppError> {
    let (original_ranges, candidate_ranges) =
        range_dependency(connection, original, candidate).await?;
    let added: Vec<Uuid> = candidate_ranges
        .difference(&original_ranges)
        .copied()
        .collect();
    if added.is_empty() {
        return Ok(Vec::new());
    }
    let (token, table) = range_reference()?;
    let declared = content_type::inventory_type_attribute_keys(token).ok_or_else(|| {
        AppError::Internal("IP range content type has no inventory policy".into())
    })?;
    let mut query = QueryBuilder::<Postgres>::new(format!(
        "SELECT t.id, to_jsonb(t) AS record FROM {table} t WHERE t.id = ANY("
    ));
    query
        .push_bind(added.clone())
        .push("::uuid[]) ORDER BY t.id FOR SHARE");
    let rows = query
        .build()
        .fetch_all(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    if rows.len() != added.len() {
        return Err(AppError::Validation(
            "Endpoint object does not exist".into(),
        ));
    }
    let mut decided = Vec::with_capacity(rows.len());
    for row in rows {
        let id: Uuid = column(&row, "id")?;
        let record: Value = column(&row, "record")?;
        let mut attributes = serde_json::Map::new();
        attributes.insert("object_type".to_string(), Value::String(token.to_string()));
        for key in declared {
            let value = record.get(*key).ok_or_else(|| {
                AppError::Internal(format!("IP range projection omits the declared key {key}"))
            })?;
            attributes.insert((*key).to_string(), value.clone());
        }
        let attributes = Value::Object(attributes);
        authorize
            .authorize(connection, Action::Read, id, attributes.clone())
            .await?;
        decided.push((id, attributes));
    }
    Ok(decided)
}

/// Replay the recorded range decisions immediately before commit; the flow,
/// scalar or member writes may have waited on a row lock or a trigger.
pub async fn recheck_ranges(
    connection: &mut PgConnection,
    authorize: &mut dyn InventoryMutationAuthorizer,
    decided: &[DecidedRange],
) -> Result<(), AppError> {
    for (id, attributes) in decided {
        authorize
            .authorize(connection, Action::Read, *id, attributes.clone())
            .await?;
    }
    Ok(())
}

/// The effective range set of the persisted and the candidate selector sets,
/// read under one consistent membership snapshot.
async fn range_dependency(
    connection: &mut PgConnection,
    original: &[&DataflowEndpointInput],
    candidate: &[&DataflowEndpointInput],
) -> Result<(BTreeSet<Uuid>, BTreeSet<Uuid>), AppError> {
    let groups = referenced_groups(original, candidate);
    let member_ranges = lock_address_groups(connection, &groups).await?;
    Ok((
        effective_ranges(original, &member_ranges),
        effective_ranges(candidate, &member_ranges),
    ))
}

fn referenced_groups(
    original: &[&DataflowEndpointInput],
    candidate: &[&DataflowEndpointInput],
) -> Vec<Uuid> {
    let mut groups: Vec<Uuid> = original
        .iter()
        .chain(candidate.iter())
        .filter(|selector| selector.object_type.is_address_group())
        .filter_map(|selector| selector.object_id)
        .collect();
    groups.sort_unstable();
    groups.dedup();
    groups
}

/// Lock each referenced group row `FOR SHARE` in sorted order, then read its
/// persisted `member` rows on the same connection.
async fn lock_address_groups(
    connection: &mut PgConnection,
    groups: &[Uuid],
) -> Result<BTreeMap<Uuid, BTreeSet<Uuid>>, AppError> {
    if groups.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (_, table) = address_group_reference()?;
    let mut query =
        QueryBuilder::<Postgres>::new(format!("SELECT id FROM {table} WHERE id = ANY("));
    query
        .push_bind(groups.to_vec())
        .push("::uuid[]) ORDER BY id FOR SHARE");
    let locked: Vec<Uuid> = query
        .build_query_scalar()
        .fetch_all(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    if locked.len() != groups.len() {
        return Err(AppError::Validation(
            "Endpoint object does not exist".into(),
        ));
    }
    let owners: Vec<_> = groups
        .iter()
        .copied()
        .map(selectors::Owner::Group)
        .collect();
    let mut members: BTreeMap<Uuid, BTreeSet<Uuid>> = BTreeMap::new();
    for row in selectors::load_many(connection, &owners).await? {
        if row.side != "member" {
            continue;
        }
        match row.input.object_type {
            EndpointType::IpRange => {
                if let Some(id) = row.input.object_id {
                    members.entry(row.owner_id).or_default().insert(id);
                }
            }
            // A stored member cannot be another address group: the member
            // validator rejects it and this writer never stores one. Ignoring it
            // would narrow the dependency set silently.
            EndpointType::AddressGroup => {
                return Err(AppError::Internal(
                    "A stored address-group member cannot reference another address group".into(),
                ));
            }
            _ => {}
        }
    }
    Ok(members)
}

fn effective_ranges(
    selectors: &[&DataflowEndpointInput],
    member_ranges: &BTreeMap<Uuid, BTreeSet<Uuid>>,
) -> BTreeSet<Uuid> {
    let mut ranges = BTreeSet::new();
    for selector in selectors {
        match selector.object_type {
            EndpointType::IpRange => {
                ranges.extend(selector.object_id);
            }
            EndpointType::AddressGroup => {
                if let Some(members) = selector.object_id.and_then(|id| member_ranges.get(&id)) {
                    ranges.extend(members);
                }
            }
            _ => {}
        }
    }
    ranges
}

fn range_reference() -> Result<(&'static str, &'static str), AppError> {
    let token = EndpointType::IpRange.as_str();
    let table = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal("IP range content type is not registered".into()))?
        .table;
    Ok((token, table))
}

fn address_group_reference() -> Result<(&'static str, &'static str), AppError> {
    let token = EndpointType::AddressGroup.as_str();
    let table = content_type::by_token(token)
        .ok_or_else(|| AppError::Internal("Address-group content type is not registered".into()))?
        .table;
    Ok((token, table))
}

/// Which of the referenced address groups already exist in the target.
///
/// A writer that builds its own candidate set needs this split: a group the same
/// transaction creates has no persisted `member` rows yet, so it cannot
/// contribute a range dependency and must not be locked by a reader that does
/// not own its creation. Nothing is locked here; the group row lock stays with
/// [`lock_address_groups`], which also refuses a missing persisted group.
pub async fn persisted_groups(
    connection: &mut PgConnection,
    groups: &[Uuid],
) -> Result<BTreeSet<Uuid>, AppError> {
    if groups.is_empty() {
        return Ok(BTreeSet::new());
    }
    let (_, table) = address_group_reference()?;
    let mut query =
        QueryBuilder::<Postgres>::new(format!("SELECT id FROM {table} WHERE id = ANY("));
    query.push_bind(groups.to_vec()).push("::uuid[])");
    let rows: Vec<Uuid> = query
        .build_query_scalar()
        .fetch_all(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    Ok(rows.into_iter().collect())
}

fn column<T>(row: &PgRow, name: &str) -> Result<T, AppError>
where
    T: for<'r> sqlx::Decode<'r, Postgres> + sqlx::Type<Postgres> + Send + Unpin,
{
    row.try_get(name).map_err(|error| {
        AppError::Database(format!(
            "Failed to read the locked reference column {name}: {error}"
        ))
    })
}
