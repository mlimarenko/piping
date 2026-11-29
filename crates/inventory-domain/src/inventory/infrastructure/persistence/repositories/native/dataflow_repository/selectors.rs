//! Native selector storage, shared by flow, address-group and sync writers.

use std::collections::HashMap;

use sqlx::{PgConnection, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::errors::{AppError, classify_sqlx_error_owned};
use crate::inventory::domain::native::{
    catalog::{MAX_ADDRESS_GROUP_MEMBERS, parse_address_mode},
    dataflow::{DataflowEndpointInput, EndpointType},
};

pub(crate) const TABLE: &str = "inventory_dataflow_selector";

#[derive(Debug, Clone, Copy)]
pub enum Owner {
    Flow(Uuid),
    Group(Uuid),
}

#[derive(Debug)]
pub struct StoredSelector {
    pub id: Uuid,
    pub owner_id: Uuid,
    pub side: String,
    pub position: i16,
    pub input: DataflowEndpointInput,
}

fn select_columns() -> String {
    let references = EndpointType::REFERENCES
        .iter()
        .map(|entry| format!("s.{}", entry.2))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT s.id, COALESCE(s.dataflow_id,s.group_id) AS owner_id, s.side, s.position, s.object_type, s.address_mode, s.tag_object_type, COALESCE({references}) AS object_id, ARRAY(SELECT x.ipaddress_id FROM inventory_dataflow_selector_ip x WHERE x.selector_id = s.id ORDER BY x.ipaddress_id LIMIT 33) AS ipaddresses"
    )
}

#[derive(sqlx::FromRow)]
struct SelectorRow {
    id: Uuid,
    owner_id: Uuid,
    side: String,
    position: i16,
    object_type: String,
    address_mode: String,
    tag_object_type: Option<String>,
    object_id: Option<Uuid>,
    ipaddresses: Vec<Uuid>,
}

fn decode(row: SelectorRow) -> Result<StoredSelector, AppError> {
    if row.ipaddresses.len() > 32 {
        return Err(AppError::Validation(
            "Native selected-IP budget exceeded".into(),
        ));
    }
    Ok(StoredSelector {
        id: row.id,
        owner_id: row.owner_id,
        side: row.side,
        position: row.position,
        input: DataflowEndpointInput {
            object_type: EndpointType::parse(&row.object_type)?,
            object_id: row.object_id,
            address_mode: parse_address_mode(&row.address_mode)?,
            tag_object_type: row
                .tag_object_type
                .as_deref()
                .map(EndpointType::parse)
                .transpose()?,
            ipaddresses: row.ipaddresses,
        },
    })
}

pub async fn load_id(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Option<StoredSelector>, AppError> {
    let mut query = QueryBuilder::<Postgres>::new(select_columns());
    query
        .push(" FROM inventory_dataflow_selector s WHERE s.id=")
        .push_bind(id);
    query
        .build_query_as::<SelectorRow>()
        .fetch_optional(connection)
        .await
        .map_err(classify_sqlx_error_owned)?
        .map(decode)
        .transpose()
}

pub async fn load(
    connection: &mut PgConnection,
    owner: Owner,
) -> Result<Vec<StoredSelector>, AppError> {
    load_many(connection, &[owner]).await
}

pub(crate) async fn load_many(
    connection: &mut PgConnection,
    owners: &[Owner],
) -> Result<Vec<StoredSelector>, AppError> {
    let Some(first) = owners.first() else {
        return Ok(Vec::new());
    };
    let column = match first {
        Owner::Flow(_) => "dataflow_id",
        Owner::Group(_) => "group_id",
    };
    let mut ids: Vec<Uuid> = owners
        .iter()
        .map(|owner| match (column, owner) {
            ("dataflow_id", Owner::Flow(id)) | ("group_id", Owner::Group(id)) => Ok(*id),
            _ => Err(AppError::Internal("Mixed selector owners".into())),
        })
        .collect::<Result<_, _>>()?;
    ids.sort_unstable();
    ids.dedup();
    let mut query = QueryBuilder::<Postgres>::new(select_columns());
    query.push(" FROM unnest(");
    query.push_bind(&ids).push(format!(
        "::uuid[]) AS owners(id) CROSS JOIN LATERAL (SELECT stored.* FROM inventory_dataflow_selector stored WHERE stored.{column} = owners.id ORDER BY stored.side, stored.position, stored.id LIMIT "
    ));
    query
        .push_bind((MAX_ADDRESS_GROUP_MEMBERS + 1) as i64)
        .push(format!(") s ORDER BY s.{column}, s.side, s.position, s.id"));
    let rows = query
        .build_query_as::<SelectorRow>()
        .fetch_all(connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    let mut counts = HashMap::new();
    rows.into_iter()
        .map(|row| {
            let count = counts.entry(row.owner_id).or_insert(0_usize);
            *count += 1;
            if *count > MAX_ADDRESS_GROUP_MEMBERS {
                return Err(AppError::Validation(
                    "Native selector row budget exceeded".into(),
                ));
            }
            decode(row)
        })
        .collect()
}

pub async fn insert(
    connection: &mut PgConnection,
    owner: Owner,
    side: &str,
    position: i16,
    selector: &DataflowEndpointInput,
) -> Result<Uuid, AppError> {
    let (flow, group) = match owner {
        Owner::Flow(id) => (Some(id), None),
        Owner::Group(id) => (None, Some(id)),
    };
    let id = Uuid::now_v7();
    let mut query = QueryBuilder::<Postgres>::new(
        "INSERT INTO inventory_dataflow_selector (id, dataflow_id, group_id, side, position, object_type, address_mode, tag_object_type",
    );
    for &(kind, _, _, _) in EndpointType::REFERENCES {
        query.push(", ").push(kind.column());
    }
    query.push(") VALUES (");
    let mut values = query.separated(", ");
    values
        .push_bind(id)
        .push_bind(flow)
        .push_bind(group)
        .push_bind(side)
        .push_bind(position)
        .push_bind(selector.object_type.as_str())
        .push_bind(selector.address_mode.as_str())
        .push_bind(selector.tag_object_type.map(EndpointType::as_str));
    for &(kind, _, _, _) in EndpointType::REFERENCES {
        values.push_bind(if selector.object_type == kind {
            selector.object_id
        } else {
            None
        });
    }
    query.push(")");
    query
        .build()
        .execute(&mut *connection)
        .await
        .map_err(classify_sqlx_error_owned)?;
    if !selector.ipaddresses.is_empty() {
        sqlx::query("INSERT INTO inventory_dataflow_selector_ip (selector_id, ipaddress_id) SELECT $1, unnest($2::uuid[])")
            .bind(id).bind(&selector.ipaddresses).execute(&mut *connection).await.map_err(classify_sqlx_error_owned)?;
    }
    Ok(id)
}
