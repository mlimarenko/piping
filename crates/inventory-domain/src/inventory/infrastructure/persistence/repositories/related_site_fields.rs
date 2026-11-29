use sqlx::{Postgres, QueryBuilder};

use crate::shared::list_query::ListValueType;

/// Emit a validated stored scalar. The caller supplies only trusted SQL aliases
/// and must apply Site, host and field applicability predicates separately.
pub(crate) fn push_site_custom_scalar(
    builder: &mut QueryBuilder<Postgres>,
    json_column: &'static str,
    name: &str,
    value_type: ListValueType,
    typed: bool,
) {
    let cast = match value_type {
        ListValueType::Text => None,
        ListValueType::Integer => Some("bigint"),
        ListValueType::Decimal => Some("numeric"),
        ListValueType::Boolean => Some("boolean"),
        ListValueType::Date => Some("date"),
        ListValueType::Datetime => Some("timestamp with time zone"),
        ListValueType::Object => Some("uuid"),
    };
    let json_type = match value_type {
        ListValueType::Integer | ListValueType::Decimal => "number",
        ListValueType::Boolean => "boolean",
        _ => "string",
    };
    builder
        .push("CASE WHEN jsonb_typeof(")
        .push(json_column)
        .push(" -> ")
        .push_bind(name.to_owned())
        .push(") = ")
        .push_bind(json_type.to_owned());
    if let Some(cast) = cast {
        builder
            .push(" AND pg_input_is_valid(")
            .push(json_column)
            .push(" ->> ")
            .push_bind(name.to_owned())
            .push(", ")
            .push_bind(cast.to_owned())
            .push(")");
    }
    if typed {
        builder
            .push(" THEN (")
            .push(json_column)
            .push(" ->> ")
            .push_bind(name.to_owned())
            .push(")");
        if let Some(cast) = cast {
            builder.push("::").push(cast);
        }
    } else {
        builder
            .push(" THEN NULLIF(")
            .push(json_column)
            .push(" -> ")
            .push_bind(name.to_owned())
            .push(", '\"\"'::jsonb)");
    }
    builder.push(" ELSE NULL END");
}
